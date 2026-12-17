//! ReplayGain 2.0: Lautheitsmessung nach ITU-R BS.1770 / EBU R128 (Crate `ebur128`),
//! Track- und Album-Gain samt Peak als Tags in die Dateien schreiben und beim Abspielen anwenden.
//!
//! Referenzpegel -18 LUFS; der Peak ist der größte True-Peak (linear, 1.0 = Vollaussteuerung).
//! Tags (lofty bildet sie je Format ab: ID3v2 `TXXX:REPLAYGAIN_*`, MP4 `----:com.apple.iTunes:…`,
//! Vorbis/Opus `REPLAYGAIN_*`): `REPLAYGAIN_TRACK_GAIN` = „-4.20 dB“, `REPLAYGAIN_TRACK_PEAK` = „0.987000“,
//! `REPLAYGAIN_ALBUM_GAIN`, `REPLAYGAIN_ALBUM_PEAK`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use ebur128::{Channel, EbuR128, Mode};
use lofty::config::WriteOptions;
use lofty::file::TaggedFileExt;
use lofty::tag::{ItemKey, Tag, TagExt};
use rust_i18n::t;

use crate::{audio, db};

/// Referenzpegel von ReplayGain 2.0 in LUFS.
pub const REFERENCE_LUFS: f64 = -18.0;

/// Gemessene Werte eines Titels. Der Analysator bleibt für die Albummessung erhalten.
pub struct Measured {
    analyzer: EbuR128,
    /// Größter True-Peak über alle Kanäle (linear)
    pub peak: f64,
}

impl Measured {
    /// Integrierte Lautheit in LUFS; `None` bei Stille (alles unter dem Gate).
    pub fn loudness(&self) -> Option<f64> {
        self.analyzer
            .loudness_global()
            .ok()
            .filter(|l| l.is_finite())
    }

    /// Track-Gain in dB (Stille: 0, es gibt nichts anzugleichen).
    pub fn gain(&self) -> f64 {
        self.loudness().map_or(0.0, gain_for)
    }
}

/// Gain in dB, der die Lautheit auf den Referenzpegel bringt.
pub fn gain_for(lufs: f64) -> f64 {
    REFERENCE_LUFS - lufs
}

/// Dekodiert die ganze Datei und misst Lautheit und Peak.
pub fn measure_file(path: &Path) -> Result<Measured> {
    let mut source = audio::open_source(path).with_context(|| path.display().to_string())?;
    let channels = u32::from(source.channels().get());
    let rate = source.sample_rate().get();
    let mut analyzer = EbuR128::new(
        channels,
        rate,
        Mode::I | Mode::SAMPLE_PEAK | Mode::TRUE_PEAK,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // Mono-Datei = auf beiden Lautsprechern gleich laut (BS.1770, „dual mono“)
    if channels == 1 {
        let _ = analyzer.set_channel(0, Channel::DualMono);
    }

    // Blockweise einspeisen (ganze Frames: Kanalzahl-Vielfache)
    let block = channels as usize * 4800;
    let mut buf: Vec<f32> = Vec::with_capacity(block);
    let mut feed = |buf: &mut Vec<f32>| -> Result<()> {
        analyzer
            .add_frames_f32(buf)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        buf.clear();
        Ok(())
    };
    for sample in &mut source {
        buf.push(sample);
        if buf.len() == block {
            feed(&mut buf)?;
        }
    }
    let whole = buf.len() - buf.len() % channels as usize;
    buf.truncate(whole);
    if !buf.is_empty() {
        feed(&mut buf)?;
    }

    let peak = (0..channels)
        .filter_map(|c| analyzer.true_peak(c).ok())
        .fold(0.0_f64, f64::max);
    Ok(Measured { analyzer, peak })
}

/// Lautheit des Albums (gemeinsames Gating über alle Titel) -> Album-Gain in dB.
pub fn album_gain(tracks: &[Measured]) -> Option<f64> {
    let lufs = EbuR128::loudness_global_multiple(tracks.iter().map(|m| &m.analyzer)).ok()?;
    lufs.is_finite().then(|| gain_for(lufs))
}

// --- Tags ---------------------------------------------------------------------------------

/// ReplayGain-Werte einer Datei (alles optional).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tags {
    pub track_gain: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain: Option<f64>,
    pub album_peak: Option<f64>,
}

impl Tags {
    /// Track- und Albumwerte vollständig vorhanden?
    pub fn is_complete(&self) -> bool {
        self.track_gain.is_some()
            && self.track_peak.is_some()
            && self.album_gain.is_some()
            && self.album_peak.is_some()
    }
}

/// „-4.20 dB“
pub fn format_gain(db: f64) -> String {
    format!("{db:.2} dB")
}

/// „0.987000“
pub fn format_peak(peak: f64) -> String {
    format!("{peak:.6}")
}

/// Liest „-4.20 dB“, „-4,2“ oder „+1.5db“ (Einheit und Groß-/Kleinschreibung egal).
pub fn parse_value(s: &str) -> Option<f64> {
    let s = s.trim();
    let s = s
        .strip_suffix("dB")
        .or_else(|| s.strip_suffix("db"))
        .or_else(|| s.strip_suffix("DB"))
        .unwrap_or(s);
    s.trim()
        .replace(',', ".")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

/// ReplayGain-Tags der Datei; `None`, wenn sie nicht lesbar ist.
pub fn read_tags(path: &Path) -> Option<Tags> {
    let tagged = db::open_tagged(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let get = |key| tag.get_string(key).and_then(parse_value);
    Some(Tags {
        track_gain: get(ItemKey::ReplayGainTrackGain),
        track_peak: get(ItemKey::ReplayGainTrackPeak),
        album_gain: get(ItemKey::ReplayGainAlbumGain),
        album_peak: get(ItemKey::ReplayGainAlbumPeak),
    })
}

/// Schreibt die Tags (Album-Werte nur, wenn angegeben); andere Tags bleiben erhalten.
pub fn write_tags(path: &Path, tags: &Tags) -> Result<()> {
    let mut tagged = db::open_tagged(path)?;
    if tagged.primary_tag().is_none() && tagged.first_tag().is_none() {
        let tag_type = tagged.primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }
    let tag = match tagged.primary_tag_mut() {
        Some(t) => t,
        None => tagged.first_tag_mut().context(t!("db.no_tag_container"))?,
    };
    if let Some(v) = tags.track_gain {
        tag.insert_text(ItemKey::ReplayGainTrackGain, format_gain(v));
    }
    if let Some(v) = tags.track_peak {
        tag.insert_text(ItemKey::ReplayGainTrackPeak, format_peak(v));
    }
    if let Some(v) = tags.album_gain {
        tag.insert_text(ItemKey::ReplayGainAlbumGain, format_gain(v));
    }
    if let Some(v) = tags.album_peak {
        tag.insert_text(ItemKey::ReplayGainAlbumPeak, format_peak(v));
    }
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

// --- Anwenden beim Abspielen ---------------------------------------------------------------

/// Welcher Gain beim Abspielen angewendet wird (Einstellung).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApplyMode {
    #[default]
    Off,
    Track,
    Album,
}

impl std::fmt::Display for ApplyMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            ApplyMode::Off => t!("rg.mode_off"),
            ApplyMode::Track => t!("rg.mode_track"),
            ApplyMode::Album => t!("rg.mode_album"),
        };
        f.write_str(&label)
    }
}

impl ApplyMode {
    pub const ALL: [ApplyMode; 3] = [ApplyMode::Off, ApplyMode::Track, ApplyMode::Album];

    /// Wert in der DB (`settings`, Schlüssel `replaygain`)
    pub fn key(self) -> &'static str {
        match self {
            ApplyMode::Off => "off",
            ApplyMode::Track => "track",
            ApplyMode::Album => "album",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == key)
    }
}

/// Lineare Verstärkung für die Wiedergabe. Der Gain (dB) wird so begrenzt, dass der Peak nicht über
/// Vollaussteuerung steigt; ohne passende Tags 1.0. Albummodus fällt auf den Track-Gain zurück.
pub fn playback_factor(tags: &Tags, mode: ApplyMode) -> f32 {
    let (gain, peak) = match mode {
        ApplyMode::Off => return 1.0,
        ApplyMode::Track => (tags.track_gain, tags.track_peak),
        ApplyMode::Album => match tags.album_gain {
            Some(g) => (Some(g), tags.album_peak),
            None => (tags.track_gain, tags.track_peak),
        },
    };
    let Some(gain) = gain else {
        return 1.0;
    };
    let mut factor = 10f64.powf(gain / 20.0);
    if let Some(peak) = peak.filter(|p| *p > 0.0) {
        factor = factor.min(1.0 / peak);
    }
    factor as f32
}

// --- Messlauf über die Mediathek ------------------------------------------------------------

/// Fortschritt: bearbeitete / alle Alben.
#[derive(Default)]
pub struct Progress {
    pub current: AtomicUsize,
    pub total: AtomicUsize,
}

/// Ergebnis eines Laufs.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub albums: usize,
    pub tracks: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// Misst alle Alben der Mediathek, deren Titel noch nicht vollständig getaggt sind, und schreibt
/// Track- und Album-Werte. Titel eines Albums werden parallel dekodiert. Ein Album mit
/// Fehler bekommt keinen Album-Gain (eine Teilmessung wäre falsch).
pub fn measure_library(
    db_path: &Path,
    cancel: &AtomicBool,
    progress: &Progress,
) -> Result<Summary> {
    let albums = db::album_files(db_path)?;
    progress.total.store(albums.len(), Ordering::Relaxed);
    progress.current.store(0, Ordering::Relaxed);
    let mut summary = Summary::default();
    for files in albums {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let done = files
            .iter()
            .all(|f| read_tags(f).is_some_and(|t| t.is_complete()));
        if done {
            summary.skipped += 1;
        } else {
            match measure_album(&files) {
                Ok(n) => {
                    summary.albums += 1;
                    summary.tracks += n;
                }
                Err(failed) => {
                    summary.errors += failed;
                }
            }
        }
        progress.current.fetch_add(1, Ordering::Relaxed);
    }
    Ok(summary)
}

/// Misst und schreibt ein Album. `Ok(Titelzahl)` oder `Err(Zahl fehlgeschlagener Dateien)`.
fn measure_album(files: &[PathBuf]) -> std::result::Result<usize, usize> {
    let results = measure_parallel(files);
    let failed = results.iter().filter(|r| r.is_err()).count();
    if failed > 0 {
        for (f, r) in files.iter().zip(&results) {
            if let Err(e) = r {
                log::warn!("ReplayGain: {}: {e:#}", f.display());
            }
        }
        return Err(failed);
    }
    let measured: Vec<Measured> = results.into_iter().map(Result::unwrap).collect();
    let album = album_gain(&measured).unwrap_or(0.0);
    let album_peak = measured.iter().map(|m| m.peak).fold(0.0_f64, f64::max);
    let mut write_errors = 0;
    for (file, m) in files.iter().zip(&measured) {
        let tags = Tags {
            track_gain: Some(m.gain()),
            track_peak: Some(m.peak),
            album_gain: Some(album),
            album_peak: Some(album_peak),
        };
        if let Err(e) = write_tags(file, &tags) {
            log::warn!("ReplayGain: {}: {e:#}", file.display());
            write_errors += 1;
        }
    }
    if write_errors > 0 {
        Err(write_errors)
    } else {
        Ok(files.len())
    }
}

/// Dekodiert die Dateien auf mehreren Threads (niedrige Priorität), Reihenfolge bleibt.
fn measure_parallel(files: &[PathBuf]) -> Vec<Result<Measured>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get().saturating_sub(1).max(1))
        .min(files.len().max(1));
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<Result<Measured>>>> =
        files.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                db::lower_thread_priority();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(i) else { break };
                    let r = measure_file(file);
                    *slots[i].lock().unwrap() = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| {
            m.into_inner()
                .unwrap()
                .unwrap_or_else(|| bail_err("nicht gemessen"))
        })
        .collect()
}

fn bail_err<T>(msg: &str) -> Result<T> {
    bail!("{msg}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn werte_formatieren_und_lesen() {
        assert_eq!(format_gain(-4.2), "-4.20 dB");
        assert_eq!(format_gain(2.0), "2.00 dB");
        assert_eq!(format_peak(0.987), "0.987000");
        for (s, v) in [
            ("-4.20 dB", -4.2),
            ("-4,2", -4.2),
            ("+1.50db", 1.5),
            (" 0.987000 ", 0.987),
        ] {
            assert!((parse_value(s).unwrap() - v).abs() < 1e-9, "{s}");
        }
        assert_eq!(parse_value("abc"), None);
        assert_eq!(parse_value("inf"), None);
    }

    #[test]
    fn wiedergabefaktor() {
        let t = Tags {
            track_gain: Some(-6.0),
            track_peak: Some(0.9),
            album_gain: Some(-3.0),
            album_peak: Some(0.95),
        };
        let db = |f: f32| 20.0 * f.log10();
        assert_eq!(playback_factor(&t, ApplyMode::Off), 1.0);
        assert!((db(playback_factor(&t, ApplyMode::Track)) + 6.0).abs() < 0.01);
        assert!((db(playback_factor(&t, ApplyMode::Album)) + 3.0).abs() < 0.01);
        // Album fehlt -> Track
        let only_track = Tags {
            album_gain: None,
            album_peak: None,
            ..t.clone()
        };
        assert!((db(playback_factor(&only_track, ApplyMode::Album)) + 6.0).abs() < 0.01);
        // positiver Gain wird durch den Peak begrenzt: 1/0.5 = 2 (≈ +6,02 dB)
        let quiet = Tags {
            track_gain: Some(10.0),
            track_peak: Some(0.5),
            ..Tags::default()
        };
        assert!((playback_factor(&quiet, ApplyMode::Track) - 2.0).abs() < 1e-4);
        // keine Tags -> unverändert
        assert_eq!(playback_factor(&Tags::default(), ApplyMode::Track), 1.0);
    }

    fn sine(amplitude_db: f64, secs: f64) -> Vec<f32> {
        let rate = 48_000.0;
        let a = 10f64.powf(amplitude_db / 20.0);
        (0..(rate * secs) as usize)
            .flat_map(|i| {
                let v = (a * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / rate).sin()) as f32;
                [v, v]
            })
            .collect()
    }

    fn analyze(samples: &[f32]) -> Measured {
        let mut a = EbuR128::new(2, 48_000, Mode::I | Mode::SAMPLE_PEAK | Mode::TRUE_PEAK).unwrap();
        a.add_frames_f32(samples).unwrap();
        let peak = (0..2)
            .filter_map(|c| a.true_peak(c).ok())
            .fold(0.0, f64::max);
        Measured { analyzer: a, peak }
    }

    #[test]
    fn sinus_minus_20_dbfs() {
        // Stereo-Sinus mit -20 dBFS Spitze: BS.1770 misst ≈ -20 LUFS (+3 dB für zwei Kanäle, -3 dB RMS)
        let m = analyze(&sine(-20.0, 5.0));
        let l = m.loudness().unwrap();
        assert!((l + 20.0).abs() < 0.2, "{l}");
        assert!((m.gain() - 2.0).abs() < 0.2, "{}", m.gain());
        assert!((m.peak - 0.1).abs() < 0.005, "{}", m.peak);
    }

    #[test]
    fn album_liegt_zwischen_den_titeln() {
        // 6 dB Unterschied: innerhalb des relativen Gates (-10 LU) zählen beide Titel
        let loud = analyze(&sine(-10.0, 5.0));
        let soft = analyze(&sine(-16.0, 5.0));
        let (gl, gs) = (loud.gain(), soft.gain());
        let album = album_gain(&[loud, soft]).unwrap();
        assert!(gl < album && album < gs, "{gl} {album} {gs}");
    }

    #[test]
    fn stille_hat_gain_null() {
        let m = analyze(&vec![0.0; 48_000 * 2 * 2]);
        assert_eq!(m.loudness(), None);
        assert_eq!(m.gain(), 0.0);
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok()
    }

    #[test]
    fn lauf_schreibt_und_ueberspringt() {
        if !ffmpeg_available() {
            eprintln!("ffmpeg nicht installiert – Test übersprungen");
            return;
        }
        let dir = std::env::temp_dir().join(format!("fya-rg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for (ext, codec) in [("mp3", "libmp3lame"), ("m4a", "aac"), ("opus", "libopus")] {
            for (name, vol) in [("laut", "-10dB"), ("leise", "-16dB")] {
                let f = dir.join(format!("{name}.{ext}"));
                let ok = std::process::Command::new("ffmpeg")
                    .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
                    .arg(format!(
                        "sine=frequency=997:duration=4:sample_rate=48000,volume={vol}"
                    ))
                    .args(["-c:a", codec])
                    .arg(&f)
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "ffmpeg für {ext}");
                files.push(f);
            }
        }
        for pair in files.chunks(2) {
            let n = measure_album(pair).expect("Messung");
            assert_eq!(n, 2);
            let (a, b) = (read_tags(&pair[0]).unwrap(), read_tags(&pair[1]).unwrap());
            assert!(a.is_complete() && b.is_complete(), "{pair:?}");
            // lauter Titel bekommt weniger Gain als der leise; Album-Werte sind gleich
            assert!(a.track_gain.unwrap() < b.track_gain.unwrap());
            assert_eq!(a.album_gain, b.album_gain);
            assert!(a.track_gain.unwrap() < a.album_gain.unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
