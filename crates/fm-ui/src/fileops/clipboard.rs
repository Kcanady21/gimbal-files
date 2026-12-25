// SPDX-License-Identifier: GPL-3.0-or-later
//! File-manager clipboard formats.
//!
//! Cut and copy put the same files on the clipboard in the formats Nautilus
//! and Dolphin read:
//!
//! - `gdk::FileList`, which GTK serializes as `text/uri-list`
//!   (`gtk-4.22.4:gdk/gdkcontentserializer.c:1045-1050`);
//! - `x-special/gnome-copied-files`: `cut` or `copy`, then one URI per line
//!   (`nautilus-50.2.2:src/nautilus-clipboard.c:54-66`);
//! - `application/x-kde-cutselection`: `1` for a cut, `0` otherwise
//!   (`kio-6.24.0:src/widgets/paste.cpp:256-263`).
//!
//! The parsing and formatting are pure and tested. The live clipboard is only
//! touched by [`write`], [`read`] and [`clear`], which the app calls from a
//! user action and which no test or agent run calls.

use std::path::PathBuf;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

pub const GNOME: &str = "x-special/gnome-copied-files";
pub const KDE: &str = "application/x-kde-cutselection";
pub const URI_LIST: &str = "text/uri-list";
/// Gimbal's private clipboard and drag type for rows inside an archive. It
/// carries through-paths, which are not real files; a Gimbal drop or paste
/// turns them into an Extract job. Another application is offered cache copies
/// through the separate `ArchiveExport` provider instead.
pub const ARCHIVE_ENTRIES: &str = "application/x-gimbal-archive-entries";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    Cut,
    Copy,
}

impl ClipboardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ClipboardMode::Cut => "cut",
            ClipboardMode::Copy => "copy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardPayload {
    pub mode: ClipboardMode,
    pub uris: Vec<String>,
    /// The URIs are through-paths into one archive, from Gimbal's private
    /// type. A paste turns them into an Extract job.
    pub archive_entries: bool,
}

/// The private type's text: one through-path URI per line.
pub fn archive_entries_text(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| gio::File::for_path(path).uri().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse the private type. Blank lines are ignored; at least one URI is
/// required. Nothing here reads the filesystem.
pub fn parse_archive_entries(text: &str) -> Result<Vec<String>, String> {
    let uris: Vec<String> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if uris.is_empty() {
        return Err("the clipboard holds no archive entries".to_string());
    }
    Ok(uris)
}

/// The Nautilus format: `cut`/`copy`, then one URI per line.
pub fn gnome_copied_files(mode: ClipboardMode, uris: &[String]) -> String {
    let mut text = mode.as_str().to_string();
    for uri in uris {
        text.push('\n');
        text.push_str(uri);
    }
    text
}

/// The Dolphin flag: `1` for a cut, `0` for a copy.
pub fn kde_cut_selection(mode: ClipboardMode) -> &'static str {
    match mode {
        ClipboardMode::Cut => "1",
        ClipboardMode::Copy => "0",
    }
}

/// Parse Nautilus's format. Empty lines are invalid, as Nautilus treats them.
pub fn parse_gnome_copied_files(text: &str) -> Result<ClipboardPayload, String> {
    let mut lines = text.split('\n');
    let mode = match lines.next().map(str::trim) {
        Some("cut") => ClipboardMode::Cut,
        Some("copy") => ClipboardMode::Copy,
        _ => return Err("the clipboard must begin with “cut” or “copy”".to_string()),
    };
    let mut uris = Vec::new();
    for line in lines {
        if line.is_empty() {
            return Err("the clipboard must not have empty lines".to_string());
        }
        uris.push(line.trim_end_matches('\r').to_string());
    }
    Ok(ClipboardPayload {
        mode,
        uris,
        archive_entries: false,
    })
}

/// Parse `text/uri-list`: blank lines and `#` comments are ignored.
pub fn parse_uri_list(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Dolphin's flag. A missing or malformed value means copy.
pub fn parse_kde_cut_selection(text: &str) -> bool {
    text.trim_start().starts_with('1')
}

/// A Dolphin cut is the KDE flag plus the URI list.
pub fn dolphin_payload(uris: Vec<String>, cut: bool) -> ClipboardPayload {
    ClipboardPayload {
        mode: if cut {
            ClipboardMode::Cut
        } else {
            ClipboardMode::Copy
        },
        uris,
        archive_entries: false,
    }
}

/// GNOME's action wins, then Dolphin's, then copy.
pub fn decide_mode(gnome: Option<ClipboardMode>, kde_cut: Option<bool>) -> ClipboardMode {
    gnome.unwrap_or_else(|| {
        if kde_cut == Some(true) {
            ClipboardMode::Cut
        } else {
            ClipboardMode::Copy
        }
    })
}

/// A cut's paste clears the clipboard once the move has finished.
pub fn clear_after_cut(mode: ClipboardMode) -> bool {
    mode == ClipboardMode::Cut
}

/// Whether a clipboard's advertised MIME types look like files.
pub fn formats_have_files<'a>(mime_types: impl IntoIterator<Item = &'a str>) -> bool {
    let mut uri = false;
    let mut file_list = false;
    let mut archive_entries = false;
    for mime in mime_types {
        if mime == URI_LIST || mime == GNOME || mime == "application/x-kde4-urilist" {
            uri = true;
        }
        if mime == "application/vnd.portal.files" {
            file_list = true;
        }
        if mime == ARCHIVE_ENTRIES {
            archive_entries = true;
        }
    }
    uri || file_list || archive_entries
}

/// Put files on a live clipboard in all three formats.
pub fn write(display: &gdk::Display, mode: ClipboardMode, paths: &[PathBuf]) -> Result<(), String> {
    let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
    let uris: Vec<String> = files.iter().map(|file| file.uri().to_string()).collect();
    let file_list = gdk::FileList::from_array(&files);

    let gnome = gnome_copied_files(mode, &uris);
    let kde = kde_cut_selection(mode);
    let providers = [
        gdk::ContentProvider::for_value(&file_list.to_value()),
        gdk::ContentProvider::for_bytes(GNOME, &glib::Bytes::from_owned(gnome.into_bytes())),
        gdk::ContentProvider::for_bytes(KDE, &glib::Bytes::from_owned(kde.as_bytes().to_vec())),
    ];
    let provider = gdk::ContentProvider::new_union(&providers);
    display
        .clipboard()
        .set_content(Some(&provider))
        .map_err(|error| error.to_string())
}

/// Put an archive selection on a live clipboard through its own provider.
///
/// Inside Gimbal the private type is read first, so a paste is A3's Extract
/// job. Another application asks for `text/uri-list`; only then does the
/// provider extract the copies under `archive-out/`. Clearing or replacing the
/// clipboard drops the provider; copies already handed over stay until the
/// sweep.
pub fn write_archive_entries(
    display: &gdk::Display,
    provider: &gdk::ContentProvider,
) -> Result<(), String> {
    display
        .clipboard()
        .set_content(Some(provider))
        .map_err(|error| error.to_string())
}

/// Empty the live clipboard.
pub fn clear(display: &gdk::Display) {
    let _ = display
        .clipboard()
        .set_content(None::<&gdk::ContentProvider>);
}

/// Whether the live clipboard advertises files, for the Paste entry.
pub fn display_has_files(display: &gdk::Display) -> bool {
    let formats = display.clipboard().formats();
    let mimes: Vec<String> = formats
        .mime_types()
        .into_iter()
        .map(|mime| mime.to_string())
        .collect();
    formats_have_files(mimes.iter().map(String::as_str))
}

/// One read from the clipboard's stream.
const READ_PIECE: usize = 64 * 1024;
/// The most text a paste reads. A path is at most 4 KiB, so this holds any
/// selection a person makes; more is refused, never cut off.
const MAX_TEXT: usize = 64 << 20;

const UNREADABLE: &str = "the clipboard could not be read";

fn read_text<F>(clipboard: &gdk::Clipboard, mime: &'static str, done: F)
where
    F: FnOnce(Result<String, String>) + 'static,
{
    clipboard.read_async(
        &[mime],
        glib::Priority::DEFAULT,
        None::<&gio::Cancellable>,
        move |result| match result {
            Ok((stream, _)) => read_to_end(stream, Vec::new(), MAX_TEXT, done),
            Err(_) => done(Err(UNREADABLE.to_string())),
        },
    );
}

/// Read `stream` to its end, one piece at a time. Another program's clipboard
/// arrives through a pipe, so one read returns only what is there so far: the
/// text is complete only when a read returns nothing.
fn read_to_end<F>(stream: gio::InputStream, mut text: Vec<u8>, limit: usize, done: F)
where
    F: FnOnce(Result<String, String>) + 'static,
{
    let next = stream.clone();
    stream.read_bytes_async(
        READ_PIECE,
        glib::Priority::DEFAULT,
        None::<&gio::Cancellable>,
        move |result| match result {
            Ok(bytes) if bytes.is_empty() => {
                done(Ok(String::from_utf8_lossy(&text).into_owned()));
            }
            Ok(bytes) if text.len() + bytes.len() > limit => {
                done(Err(format!(
                    "the clipboard holds more than {} MB of file names",
                    limit >> 20
                )));
            }
            Ok(bytes) => {
                text.extend_from_slice(&bytes);
                read_to_end(next, text, limit, done);
            }
            Err(_) => done(Err(UNREADABLE.to_string())),
        },
    );
}

/// An injectable clipboard source. Production uses the live GTK clipboard;
/// tests can pause, fail or return payloads without touching the desktop.
pub trait Reader {
    fn read(
        &self,
        display: Option<&gdk::Display>,
        done: Box<dyn FnOnce(Result<ClipboardPayload, String>)>,
    );
}

/// The real clipboard, read asynchronously through GTK.
pub struct SystemReader;

impl Reader for SystemReader {
    fn read(
        &self,
        display: Option<&gdk::Display>,
        done: Box<dyn FnOnce(Result<ClipboardPayload, String>)>,
    ) {
        let Some(display) = display else {
            done(Err("the window has no display".to_string()));
            return;
        };
        read(display, done);
    }
}

/// Read the clipboard's files and cut/copy intent, without blocking the main
/// loop. The callback runs on the main context.
pub fn read<F>(display: &gdk::Display, done: F)
where
    F: FnOnce(Result<ClipboardPayload, String>) + 'static,
{
    let clipboard = display.clipboard();
    let formats = clipboard.formats();
    let has_gnome = formats.contain_mime_type(GNOME);
    let has_kde = formats.contain_mime_type(KDE);

    // Gimbal's own archive rows win over every foreign format.
    if formats.contain_mime_type(ARCHIVE_ENTRIES) {
        read_text(&clipboard, ARCHIVE_ENTRIES, move |text| {
            done(text.and_then(|text| {
                parse_archive_entries(&text).map(|uris| ClipboardPayload {
                    mode: ClipboardMode::Copy,
                    uris,
                    archive_entries: true,
                })
            }));
        });
        return;
    }

    if has_gnome {
        read_text(&clipboard, GNOME, move |text| {
            done(text.and_then(|text| parse_gnome_copied_files(&text)));
        });
        return;
    }

    if has_kde {
        let clip = clipboard.clone();
        read_text(&clipboard, KDE, move |flag| {
            let cut = flag.is_ok_and(|flag| parse_kde_cut_selection(&flag));
            read_text(&clip, URI_LIST, move |text| {
                done(listed_files(text).map(|uris| dolphin_payload(uris, cut)));
            });
        });
        return;
    }

    read_text(&clipboard, URI_LIST, move |text| {
        done(listed_files(text).map(|uris| ClipboardPayload {
            mode: decide_mode(None, None),
            uris,
            archive_entries: false,
        }));
    });
}

/// The URIs of a `text/uri-list`, which must name something.
fn listed_files(text: Result<String, String>) -> Result<Vec<String>, String> {
    let uris = parse_uri_list(&text?);
    if uris.is_empty() {
        return Err("the clipboard holds no files".to_string());
    }
    Ok(uris)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "file:///home/kyle/one.txt";
    const TWO: &str = "file:///home/kyle/two.txt";

    #[test]
    fn cut_and_copy_build_the_nautilus_and_dolphin_formats() {
        let uris = vec![ONE.to_string(), TWO.to_string()];
        assert_eq!(
            gnome_copied_files(ClipboardMode::Cut, &uris),
            "cut\nfile:///home/kyle/one.txt\nfile:///home/kyle/two.txt"
        );
        assert_eq!(
            gnome_copied_files(ClipboardMode::Copy, &uris),
            "copy\nfile:///home/kyle/one.txt\nfile:///home/kyle/two.txt"
        );
        assert_eq!(kde_cut_selection(ClipboardMode::Cut), "1");
        assert_eq!(kde_cut_selection(ClipboardMode::Copy), "0");
    }

    #[test]
    fn a_nautilus_copy_parses() {
        let text = format!("copy\n{ONE}\n{TWO}");
        let payload = parse_gnome_copied_files(&text).unwrap();
        assert_eq!(payload.mode, ClipboardMode::Copy);
        assert_eq!(payload.uris, [ONE, TWO]);
    }

    #[test]
    fn a_nautilus_cut_parses() {
        let payload = parse_gnome_copied_files(&format!("cut\n{ONE}")).unwrap();
        assert_eq!(payload.mode, ClipboardMode::Cut);
        assert_eq!(payload.uris, [ONE]);
    }

    #[test]
    fn a_dolphin_cut_parses_from_its_flag_and_uri_list() {
        let text = format!("# a comment\n{ONE}\n\n{TWO}\n");
        let uris = parse_uri_list(&text);
        assert_eq!(uris, [ONE, TWO]);
        assert!(parse_kde_cut_selection("1"));
        assert!(!parse_kde_cut_selection("0"));
        assert!(!parse_kde_cut_selection(""));
        let payload = dolphin_payload(uris, parse_kde_cut_selection("1"));
        assert_eq!(payload.mode, ClipboardMode::Cut);
    }

    #[test]
    fn a_plain_uri_list_is_a_copy() {
        let payload = ClipboardPayload {
            mode: decide_mode(None, None),
            uris: parse_uri_list(&format!("{ONE}\n{TWO}")),
            archive_entries: false,
        };
        assert_eq!(payload.mode, ClipboardMode::Copy);
        assert_eq!(payload.uris.len(), 2);
    }

    #[test]
    fn gnome_wins_over_kde_and_a_bad_gnome_string_is_an_error() {
        assert_eq!(
            decide_mode(Some(ClipboardMode::Copy), Some(true)),
            ClipboardMode::Copy
        );
        assert_eq!(
            decide_mode(Some(ClipboardMode::Cut), Some(false)),
            ClipboardMode::Cut
        );
        assert!(parse_gnome_copied_files("paste\nfile:///a").is_err());
        assert!(parse_gnome_copied_files("copy\nfile:///a\n\nfile:///b").is_err());
    }

    #[test]
    fn files_are_recognised_from_the_advertised_formats() {
        assert!(formats_have_files([URI_LIST]));
        assert!(formats_have_files([GNOME]));
        assert!(formats_have_files(["application/x-kde4-urilist"]));
        assert!(formats_have_files(["image/png", URI_LIST]));
        assert!(!formats_have_files(["text/plain"]));
        assert!(!formats_have_files(std::iter::empty()));
    }

    struct FakeReader {
        result: Result<ClipboardPayload, String>,
    }

    impl Reader for FakeReader {
        fn read(
            &self,
            _display: Option<&gdk::Display>,
            done: Box<dyn FnOnce(Result<ClipboardPayload, String>)>,
        ) {
            done(self.result.clone());
        }
    }

    #[test]
    fn the_injected_reader_delivers_success_and_failure_without_gtk() {
        let reader = FakeReader {
            result: Ok(ClipboardPayload {
                mode: ClipboardMode::Cut,
                uris: vec![ONE.to_string()],
                archive_entries: false,
            }),
        };
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = std::rc::Rc::clone(&seen);
        reader.read(
            None,
            Box::new(move |result| *slot.borrow_mut() = Some(result)),
        );
        let payload = seen.borrow_mut().take().expect("result").expect("payload");
        assert_eq!(payload.mode, ClipboardMode::Cut);
        assert_eq!(payload.uris, [ONE]);

        let reader = FakeReader {
            result: Err("the clipboard could not be read".to_string()),
        };
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = std::rc::Rc::clone(&seen);
        reader.read(
            None,
            Box::new(move |result| *slot.borrow_mut() = Some(result)),
        );
        assert!(seen.borrow_mut().take().expect("result").is_err());
    }

    #[test]
    fn archive_entries_use_the_private_type_and_no_foreign_format() {
        let paths = vec![
            PathBuf::from("/tmp/a.zip/docs/x.txt"),
            PathBuf::from("/tmp/a.zip/photos"),
        ];
        let text = archive_entries_text(&paths);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("file:///tmp/a.zip/docs/x.txt"));
        let parsed = parse_archive_entries(&text).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], lines[0]);
        assert!(parse_archive_entries("").is_err());
        assert_eq!(
            parse_archive_entries("\nfile:///a.zip/x\n\r\n").unwrap(),
            ["file:///a.zip/x"]
        );
        assert!(formats_have_files([ARCHIVE_ENTRIES]));
        assert!(!ARCHIVE_ENTRIES.contains("uri-list"));
    }

    #[test]
    fn a_cut_clears_the_clipboard_after_its_paste() {
        assert!(clear_after_cut(ClipboardMode::Cut));
        assert!(!clear_after_cut(ClipboardMode::Copy));
    }

    /// Run the default main context until `slot` is filled.
    fn wait<T>(slot: &std::rc::Rc<std::cell::RefCell<Option<T>>>) -> T {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(value) = slot.borrow_mut().take() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the clipboard never answered"
            );
            context.iteration(true);
        }
    }

    fn run_inner(inner: &str) {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", inner, "--ignored", "--nocapture"])
            .output()
            .expect("the owned clipboard process");
        assert!(
            output.status.success(),
            "{inner} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_paste_receives_every_file_of_a_big_selection() {
        run_inner("fileops::clipboard::tests::a_paste_receives_every_file_inner");
    }

    #[test]
    #[ignore = "runs in its own process: gtk::init owns the default main context"]
    fn a_paste_receives_every_file_inner() {
        gtk::init().expect("the clipboard regression needs a GTK display");
        let display = gdk::Display::default().expect("a display");
        let deep = "/home/kyle/Documents/03.) Code-Projects/gimbal-files/docs/research/captures";
        // 660 short names pass 64 KiB, once the end of the one read.
        for folder in ["/home/kyle/Pictures/2026", deep] {
            let paths: Vec<PathBuf> = (0..2000)
                .map(|n| PathBuf::from(format!("{folder}/IMG_20261224_{n:06}.jpg")))
                .collect();
            write(&display, ClipboardMode::Cut, &paths).expect("written");
            let got = std::rc::Rc::new(std::cell::RefCell::new(None));
            let slot = got.clone();
            read(&display, move |result| *slot.borrow_mut() = Some(result));
            let payload = wait(&got).expect("a payload");
            assert_eq!(payload.mode, ClipboardMode::Cut);
            let received: Vec<PathBuf> = payload
                .uris
                .iter()
                .filter_map(|uri| gio::File::for_uri(uri).path())
                .collect();
            assert!(
                received == paths,
                "{} of {} arrived",
                received.len(),
                paths.len()
            );
        }
    }

    #[test]
    fn a_text_past_the_limit_is_refused_never_cut() {
        run_inner("fileops::clipboard::tests::a_text_past_the_limit_is_refused_inner");
    }

    #[test]
    #[ignore = "runs in its own process: it runs the default main context"]
    fn a_text_past_the_limit_is_refused_inner() {
        let text = "x".repeat(3 << 20);
        for (limit, whole) in [(3 << 20, true), ((3 << 20) - 1, false)] {
            let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from(text.as_bytes()));
            let got = std::rc::Rc::new(std::cell::RefCell::new(None));
            let slot = got.clone();
            read_to_end(stream.upcast(), Vec::new(), limit, move |result| {
                *slot.borrow_mut() = Some(result)
            });
            match wait(&got) {
                Ok(read) => assert!(whole && read == text),
                Err(why) => assert!(!whole && why.contains("more than 2 MB"), "{why}"),
            }
        }
    }
}
