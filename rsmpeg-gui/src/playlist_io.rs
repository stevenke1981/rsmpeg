//! Playlist file I/O (M3U / M3U8), recursive media discovery, natural sorting and name filtering.
//!
//! Everything here is pure logic on strings and the filesystem; no UI types are involved.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::io;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;

use crate::playlist::is_supported_media_extension;

/// Return `true` when `path` has an `.m3u` or `.m3u8` extension (case-insensitive).
pub fn is_playlist_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8"))
        .unwrap_or(false)
}

/// Return `true` when `s` starts with a URL scheme such as `http://` (two or more scheme chars,
/// so Windows drive letters like `C:\` or `C://` are not mistaken for URLs).
fn url_scheme(s: &str) -> Option<&str> {
    let idx = s.find("://")?;
    let scheme = &s[..idx];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if scheme.len() < 2
        || !first.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some(scheme)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Convert the part of a `file://` URL after the scheme into a filesystem path string.
fn file_url_to_path(rest: &str) -> String {
    let rest = if rest.starts_with("localhost/") {
        &rest["localhost".len()..]
    } else {
        rest
    };
    let decoded = percent_decode(rest);
    let b = decoded.as_bytes();
    // "/C:/dir" -> "C:/dir"
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        return decoded[1..].to_string();
    }
    decoded
}

/// Parse M3U / M3U8 text into a list of paths.
///
/// Blank lines and `#` directives are skipped, a UTF-8 BOM and surrounding whitespace or quotes
/// are stripped, relative entries are resolved against `base_dir`, `file://` URLs are converted to
/// paths, other URL schemes (`http://`, ...) are ignored, and duplicates are removed (order kept).
pub fn parse_m3u(text: &str, base_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut line = raw.trim_start_matches('\u{feff}').trim();
        if line.len() >= 2
            && ((line.starts_with('"') && line.ends_with('"'))
                || (line.starts_with('\'') && line.ends_with('\'')))
        {
            line = line[1..line.len() - 1].trim();
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let path_str: String = match url_scheme(line) {
            Some(scheme) if scheme.eq_ignore_ascii_case("file") => {
                file_url_to_path(&line[scheme.len() + 3..])
            }
            Some(_) => continue,
            None => line.to_string(),
        };
        if path_str.is_empty() {
            continue;
        }
        let mut path = PathBuf::from(path_str);
        if !path.is_absolute() && !path.has_root() {
            if let Some(base) = base_dir {
                path = base.join(path);
            }
        }
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

/// Serialize paths as extended M3U text (`#EXTM3U`, then `#EXTINF:-1,<stem>` and the path per entry).
pub fn write_m3u(paths: &[PathBuf]) -> String {
    let mut out = String::from("#EXTM3U\n");
    for p in paths {
        let stem = p
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push_str("#EXTINF:-1,");
        out.push_str(&stem);
        out.push('\n');
        out.push_str(&p.to_string_lossy());
        out.push('\n');
    }
    out
}

/// Read an M3U/M3U8 file (lossy UTF-8); relative entries resolve against the file's directory.
pub fn load_playlist_file(path: &Path) -> io::Result<Vec<PathBuf>> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(parse_m3u(&text, path.parent()))
}

/// Write `paths` to `path` as an M3U8 playlist.
pub fn save_playlist_file(path: &Path, paths: &[PathBuf]) -> io::Result<()> {
    std::fs::write(path, write_m3u(paths))
}

/// Recursively collect supported media files under `dir`.
///
/// `max_depth` 0 means only files directly inside `dir`. Symlinked directories are not followed.
/// Within each directory files come first, then subdirectories, each sorted with [`natural_cmp`].
/// Collection stops once `max_files` entries were found. Unreadable directories are skipped.
pub fn collect_media_recursive(dir: &Path, max_depth: usize, max_files: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if max_files > 0 {
        walk(dir, 0, max_depth, max_files, &mut out);
    }
    out
}

fn walk(dir: &Path, depth: usize, max_depth: usize, max_files: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            dirs.push(path);
        } else if ft.is_file() {
            if is_supported_media_extension(&path) {
                files.push(path);
            }
        } else if ft.is_symlink()
            && std::fs::metadata(&path)
                .map(|m| m.is_file())
                .unwrap_or(false)
            && is_supported_media_extension(&path)
        {
            files.push(path);
        }
    }
    let by_name = |a: &PathBuf, b: &PathBuf| {
        natural_cmp(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    };
    files.sort_by(by_name);
    dirs.sort_by(by_name);
    for f in files {
        if out.len() >= max_files {
            return;
        }
        out.push(f);
    }
    if depth >= max_depth {
        return;
    }
    for d in dirs {
        if out.len() >= max_files {
            return;
        }
        walk(&d, depth + 1, max_depth, max_files, out);
    }
}

fn take_digits(it: &mut Peekable<Chars<'_>>) -> String {
    let mut s = String::new();
    while let Some(&c) = it.peek() {
        if c.is_ascii_digit() {
            s.push(c);
            it.next();
        } else {
            break;
        }
    }
    s
}

/// Natural, case-insensitive comparison: digit runs compare numerically (`"ep2" < "ep10"`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let da = take_digits(&mut ia);
                    let db = take_digits(&mut ib);
                    let ta = da.trim_start_matches('0');
                    let tb = db.trim_start_matches('0');
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    ia.next();
                    ib.next();
                    let la = ca.to_lowercase().next().unwrap_or(ca);
                    let lb = cb.to_lowercase().next().unwrap_or(cb);
                    let ord = la.cmp(&lb);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
}

/// Return indices of `names` containing every whitespace-separated term of `query`
/// (case-insensitive, Unicode lowercase). An empty or blank query matches everything.
pub fn filter_indices<S: AsRef<str>>(names: &[S], query: &str) -> Vec<usize> {
    let terms: Vec<String> = query.split_whitespace().map(|t| t.to_lowercase()).collect();
    names
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            if terms.is_empty() {
                return true;
            }
            let hay = n.as_ref().to_lowercase();
            terms.iter().all(|t| hay.contains(t.as_str()))
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let d = std::env::temp_dir().join(format!(
            "rsmpeg_gui_pio_{tag}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn playlist_extension_detection() {
        assert!(is_playlist_extension(Path::new("a.m3u")));
        assert!(is_playlist_extension(Path::new("a.M3U8")));
        assert!(!is_playlist_extension(Path::new("a.mp3")));
        assert!(!is_playlist_extension(Path::new("m3u")));
    }

    #[test]
    fn parse_skips_comments_blank_and_handles_bom_crlf_quotes() {
        let text = "\u{feff}#EXTM3U\r\n#EXTINF:-1,Title\r\n\r\n  \"C:\\Music\\a.mp3\"  \r\n'/tmp/b.mp3'\r\n";
        let got = parse_m3u(text, None);
        assert_eq!(
            got,
            vec![
                PathBuf::from("C:\\Music\\a.mp3"),
                PathBuf::from("/tmp/b.mp3")
            ]
        );
    }

    #[test]
    fn parse_resolves_relative_and_keeps_absolute() {
        let base = Path::new("/base/dir");
        let got = parse_m3u("sub/a.mp4\n/abs/b.mp4\n", Some(base));
        assert_eq!(got[0], base.join("sub/a.mp4"));
        assert_eq!(got[1], PathBuf::from("/abs/b.mp4"));
        let none = parse_m3u("rel.mp4\n", None);
        assert_eq!(none, vec![PathBuf::from("rel.mp4")]);
    }

    #[test]
    fn parse_file_urls_and_skips_other_schemes() {
        let text = "file:///C:/Videos/My%20Movie.mp4\nfile:///home/u/a%E4%B8%AD.mp4\nhttp://example.com/x.mp4\nHTTPS://example.com/y.mp4\nrtsp://cam/stream\nfile://localhost/tmp/z.mp4\n";
        let got = parse_m3u(text, None);
        assert_eq!(
            got,
            vec![
                PathBuf::from("C:/Videos/My Movie.mp4"),
                PathBuf::from("/home/u/a中.mp4"),
                PathBuf::from("/tmp/z.mp4"),
            ]
        );
    }

    #[test]
    fn parse_does_not_treat_drive_letter_as_url() {
        let got = parse_m3u("C://weird/a.mp4\nD:\\x.mp4\n", None);
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn parse_dedups_preserving_order() {
        let got = parse_m3u("b.mp4\na.mp4\nb.mp4\n\"a.mp4\"\n", None);
        assert_eq!(got, vec![PathBuf::from("b.mp4"), PathBuf::from("a.mp4")]);
    }

    #[test]
    fn percent_decode_edge_cases() {
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%zz"), "a%zz");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%41"), "A");
    }

    #[test]
    fn write_then_parse_round_trip() {
        let paths = vec![PathBuf::from("/m/one.mp4"), PathBuf::from("/m/sub/二.mkv")];
        let text = write_m3u(&paths);
        assert!(text.starts_with("#EXTM3U\n#EXTINF:-1,one\n"));
        assert!(text.contains("#EXTINF:-1,二\n"));
        assert_eq!(parse_m3u(&text, None), paths);
        assert_eq!(write_m3u(&[]), "#EXTM3U\n");
    }

    #[test]
    fn save_and_load_playlist_file_round_trip() {
        let dir = unique_dir("saveload");
        let file = dir.join("list.m3u8");
        let paths = vec![dir.join("a.mp4"), dir.join("b.mp3")];
        save_playlist_file(&file, &paths).unwrap();
        assert_eq!(load_playlist_file(&file).unwrap(), paths);

        fs::write(&file, "\u{feff}#EXTM3U\r\nrel/x.mp4\r\n").unwrap();
        assert_eq!(
            load_playlist_file(&file).unwrap(),
            vec![dir.join("rel/x.mp4")]
        );
        assert!(load_playlist_file(&dir.join("missing.m3u")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_recursive_depth_order_and_limits() {
        let root = unique_dir("collect");
        fs::create_dir_all(root.join("b_sub/deep")).unwrap();
        fs::create_dir_all(root.join("a_sub")).unwrap();
        for f in [
            "ep10.mp4",
            "ep2.mp4",
            "notes.txt",
            "a_sub/x1.mkv",
            "b_sub/y.mp3",
            "b_sub/deep/z.mp4",
        ] {
            fs::write(root.join(f), b"x").unwrap();
        }
        let names = |v: &[PathBuf]| -> Vec<String> {
            v.iter()
                .map(|p| {
                    p.strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect()
        };

        let d0 = collect_media_recursive(&root, 0, 100);
        assert_eq!(names(&d0), vec!["ep2.mp4", "ep10.mp4"]);

        let d1 = collect_media_recursive(&root, 1, 100);
        assert_eq!(
            names(&d1),
            vec!["ep2.mp4", "ep10.mp4", "a_sub/x1.mkv", "b_sub/y.mp3"]
        );

        let d2 = collect_media_recursive(&root, 5, 100);
        assert_eq!(
            names(&d2),
            vec![
                "ep2.mp4",
                "ep10.mp4",
                "a_sub/x1.mkv",
                "b_sub/y.mp3",
                "b_sub/deep/z.mp4"
            ]
        );

        assert_eq!(collect_media_recursive(&root, 5, 3).len(), 3);
        assert_eq!(collect_media_recursive(&root, 5, 1).len(), 1);
        assert!(collect_media_recursive(&root, 5, 0).is_empty());
        assert!(collect_media_recursive(&root.join("nope"), 5, 10).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn natural_cmp_orders_numbers_and_case() {
        assert_eq!(natural_cmp("ep2", "ep10"), Ordering::Less);
        assert_eq!(natural_cmp("ep10", "ep2"), Ordering::Greater);
        assert_eq!(natural_cmp("EP2", "ep2"), Ordering::Equal);
        assert_eq!(natural_cmp("a", "B"), Ordering::Less);
        assert_eq!(natural_cmp("a01", "a1"), Ordering::Equal);
        assert_eq!(natural_cmp("a", "a1"), Ordering::Less);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
        assert_eq!(natural_cmp("1x", "1y"), Ordering::Less);
        assert_eq!(natural_cmp("s1e10", "s1e9"), Ordering::Greater);
        let mut v = vec!["ep10", "Ep1", "ep2", "ep1a"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["Ep1", "ep1a", "ep2", "ep10"]);
    }

    #[test]
    fn filter_indices_matches_all_terms() {
        let names = [
            "Holiday Video.mp4",
            "work_meeting.MKV",
            "假期 影片.mp4",
            "ÄPFEL.mp4",
        ];
        assert_eq!(filter_indices(&names, ""), vec![0, 1, 2, 3]);
        assert_eq!(filter_indices(&names, "   "), vec![0, 1, 2, 3]);
        assert_eq!(filter_indices(&names, "video"), vec![0]);
        assert_eq!(filter_indices(&names, "MP4 hol"), vec![0]);
        assert_eq!(filter_indices(&names, "mkv"), vec![1]);
        assert_eq!(filter_indices(&names, "影片"), vec![2]);
        assert_eq!(filter_indices(&names, "假期 mp4"), vec![2]);
        assert_eq!(filter_indices(&names, "äpfel"), vec![3]);
        assert!(filter_indices(&names, "nothing").is_empty());
        let owned: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        assert_eq!(filter_indices(&owned, "work"), vec![1]);
    }
}
