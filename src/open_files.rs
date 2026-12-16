//! „Öffnen mit FYA“: Audiodateien, die das Betriebssystem übergibt (Startargumente unter
//! Windows/Linux, Apple-Event `odoc` unter macOS), und das Einsortieren in die Mediathek.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use iced::futures::{Stream, StreamExt, stream};

use crate::db::{self, ImportInfo};

/// Ordnername, wenn weder Tag noch Dateiname einen Künstler/ein Album ergeben
/// (bewusst nicht lokalisiert: es ist ein Ordner auf der Platte).
pub const UNKNOWN_ARTIST: &str = "Unknown Artist";
pub const UNKNOWN_ALBUM: &str = "Unknown Album";
/// Künstlerordner der Sampler (siehe `COMPILATIONS` in `main.rs`)
const COMPILATIONS: &str = "Compilations";

/// Nur Dateien mit einer unterstützten Endung.
pub fn is_supported(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        db::AUDIO_EXTENSIONS
            .iter()
            .any(|x| x.eq_ignore_ascii_case(e))
    })
}

/// Dateien aus den Startargumenten (Windows/Linux: „Öffnen mit“, `fya song.mp3`).
pub fn from_args() -> Vec<PathBuf> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.is_file() && is_supported(p))
        .collect()
}

type Channel = (
    UnboundedSender<Vec<PathBuf>>,
    Mutex<Option<UnboundedReceiver<Vec<PathBuf>>>>,
);

fn channel() -> &'static Channel {
    static CHANNEL: OnceLock<Channel> = OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = unbounded();
        (tx, Mutex::new(Some(rx)))
    })
}

/// Vom Betriebssystem zur Laufzeit übergebene Dateien (macOS) als Stream für `Subscription::run`.
pub fn requests() -> impl Stream<Item = Vec<PathBuf>> {
    match channel().1.lock().unwrap().take() {
        Some(rx) => rx.left_stream(),
        None => stream::pending().right_stream(),
    }
}

/// Zielordner und -datei in der Mediathek: `<root>/<Künstler>/<Album>/<Dateiname>`.
/// Künstler: Tag, sonst Dateiname (`Artist - Title`), sonst „Unknown Artist“; Sampler
/// (Compilation-Tag) kommen nach „Compilations“. Album: Tag, sonst „Unknown Album“.
pub fn import_target(root: &Path, info: &ImportInfo, file: &Path) -> PathBuf {
    let artist = if info.compilation {
        COMPILATIONS
    } else {
        info.artist.as_deref().unwrap_or(UNKNOWN_ARTIST)
    };
    let album = info.album.as_deref().unwrap_or(UNKNOWN_ALBUM);
    root.join(folder_name(artist, UNKNOWN_ARTIST))
        .join(folder_name(album, UNKNOWN_ALBUM))
        .join(file.file_name().unwrap_or_default())
}

/// Ordnername aus einem Tag: Sonderzeichen ersetzt, ohne Leerraum/Punkte am Rand.
fn folder_name(s: &str, fallback: &str) -> String {
    let name = db::sanitize_folder_name(s.trim());
    // „.“ und „..“ sowie ein Punkt am Ende sind als Ordnername problematisch (Windows)
    let name = name.trim().trim_end_matches('.').trim();
    if name.is_empty() {
        fallback.to_string()
    } else {
        name.to_string()
    }
}

/// Verschiebt die Datei an `target` (Ordner werden angelegt). Überschreibt nie etwas.
pub fn move_into_library(file: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        bail!(rust_i18n::t!("open.target_exists", path = target.display()));
    }
    let dir = target.parent().context("kein Zielordner")?;
    std::fs::create_dir_all(dir)
        .with_context(|| rust_i18n::t!("open.create_dir", path = dir.display()))?;
    if std::fs::rename(file, target).is_ok() {
        return Ok(());
    }
    // anderes Laufwerk: kopieren, dann Original löschen
    std::fs::copy(file, target)
        .with_context(|| rust_i18n::t!("open.copy_failed", path = target.display()))?;
    std::fs::remove_file(file)
        .with_context(|| rust_i18n::t!("open.remove_failed", path = file.display()))?;
    Ok(())
}

/// Gibt an die Anwendung weiter, welche Dateien das System geöffnet haben möchte.
#[cfg(target_os = "macos")]
pub fn register_system_handler() {
    macos::register();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::Bool;
    use objc2::runtime::NSObject;
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_foundation::{
        NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSNotificationCenter,
        NSString, NSURL, NSURLBookmarkResolutionOptions,
    };

    // Vier-Zeichen-Codes: 'aevt' / 'odoc' / '----' / 'furl'
    const CORE_EVENT_CLASS: u32 = 0x6165_7674;
    const OPEN_DOCUMENTS: u32 = 0x6F64_6F63;
    const DIRECT_OBJECT: u32 = 0x2D2D_2D2D;
    const FILE_URL: u32 = 0x6675_726C;
    const BOOKMARK: u32 = 0x626D_726B; // 'bmrk'

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FyaOpenDocumentsHandler"]
        struct Handler;

        impl Handler {
            // AppKit setzt seine eigenen Handler in `finishLaunching`; erst die Benachrichtigung
            // danach (noch vor dem Apple-Event des Starts) darf unseren eintragen.
            #[unsafe(method(willFinishLaunching:))]
            fn will_finish_launching(&self, _note: &NSNotification) {
                install(self);
            }

            #[unsafe(method(handleOpenDocuments:withReplyEvent:))]
            fn handle(&self, event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
                let files = paths(event);
                if !files.is_empty() {
                    let _ = super::channel().0.unbounded_send(files);
                }
            }
        }
    );

    /// Pfade aus dem Apple-Event: je nach Absender als `furl` oder als Bookmark (`bmrk`, Finder).
    fn paths(event: &NSAppleEventDescriptor) -> Vec<PathBuf> {
        let Some(list) = event.paramDescriptorForKeyword(DIRECT_OBJECT) else {
            return Vec::new();
        };
        (1..=list.numberOfItems())
            .filter_map(|i| list.descriptorAtIndex(i))
            .filter_map(|d| url_of(&d))
            .filter_map(|url| url.path())
            .map(|p| PathBuf::from(p.to_string()))
            .filter(|p| super::is_supported(p))
            .collect()
    }

    fn url_of(d: &NSAppleEventDescriptor) -> Option<Retained<NSURL>> {
        if d.descriptorType() == BOOKMARK {
            let mut stale = Bool::NO;
            return unsafe {
                NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                    &d.data(),
                    NSURLBookmarkResolutionOptions::empty(),
                    None,
                    &mut stale,
                )
            }
            .ok();
        }
        let s = d.coerceToDescriptorType(FILE_URL)?.stringValue()?;
        NSURL::URLWithString(&s)
    }

    fn install(handler: &Handler) {
        let manager = NSAppleEventManager::sharedAppleEventManager();
        unsafe {
            manager.setEventHandler_andSelector_forEventClass_andEventID(
                handler,
                sel!(handleOpenDocuments:withReplyEvent:),
                CORE_EVENT_CLASS,
                OPEN_DOCUMENTS,
            );
        }
    }

    /// Muss vor dem Start der Ereignisschleife aufgerufen werden (Hauptthread).
    pub fn register() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let handler: Retained<Handler> = unsafe { msg_send![Handler::alloc(mtm), init] };
        let name = NSString::from_str("NSApplicationWillFinishLaunchingNotification");
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &handler,
                sel!(willFinishLaunching:),
                Some(&name),
                None,
            );
        }
        // Weder Notification Center noch Event Manager halten den Handler fest:
        // für die Laufzeit der App behalten
        std::mem::forget(handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(artist: Option<&str>, album: Option<&str>) -> ImportInfo {
        ImportInfo {
            title: "T".into(),
            artist: artist.map(Into::into),
            artist_tag: artist.map(Into::into),
            album: album.map(Into::into),
            compilation: false,
            track_no: None,
            duration_secs: 0,
        }
    }

    #[test]
    fn endungen() {
        assert!(is_supported(Path::new("/a/b.MP3")));
        assert!(is_supported(Path::new("x.opus")));
        assert!(!is_supported(Path::new("x.txt")));
        assert!(!is_supported(Path::new("mp3")));
    }

    #[test]
    fn ziel_aus_tags() {
        let t = import_target(
            Path::new("/m"),
            &info(Some("AC/DC"), Some("Back in Black")),
            Path::new("/tmp/01 Hells Bells.mp3"),
        );
        assert_eq!(t, Path::new("/m/AC_DC/Back in Black/01 Hells Bells.mp3"));
    }

    #[test]
    fn ziel_fallbacks() {
        let f = Path::new("/tmp/x.mp3");
        assert_eq!(
            import_target(Path::new("/m"), &info(Some("Foo"), None), f),
            Path::new("/m/Foo/Unknown Album/x.mp3")
        );
        assert_eq!(
            import_target(Path::new("/m"), &info(None, None), f),
            Path::new("/m/Unknown Artist/Unknown Album/x.mp3")
        );
        // nur Leerraum/Punkte -> Fallback
        assert_eq!(
            import_target(Path::new("/m"), &info(Some(" . "), Some("..")), f),
            Path::new("/m/Unknown Artist/Unknown Album/x.mp3")
        );
        let mut comp = info(Some("Various"), Some("Hits"));
        comp.compilation = true;
        assert_eq!(
            import_target(Path::new("/m"), &comp, f),
            Path::new("/m/Compilations/Hits/x.mp3")
        );
    }

    #[test]
    fn verschieben_ueberschreibt_nicht() {
        let dir = std::env::temp_dir().join(format!("fya-open-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.mp3");
        std::fs::write(&src, b"x").unwrap();
        let target = dir.join("root/Artist/Album/a.mp3");
        move_into_library(&src, &target).unwrap();
        assert!(target.is_file() && !src.exists());

        let src2 = dir.join("b.mp3");
        std::fs::write(&src2, b"y").unwrap();
        assert!(move_into_library(&src2, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"x");
        assert!(src2.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
