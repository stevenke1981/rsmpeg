//! Pure single-line text editing used by the GPUI input handler (IME composition, commit,
//! paste, Backspace). Ranges coming from the platform are UTF-16 offsets; the buffer and the
//! marked (composing) range are stored as UTF-8 byte offsets.

use std::ops::Range;

/// Convert a UTF-16 offset into a byte offset (clamped to the string length).
pub fn utf16_to_byte(s: &str, utf16: usize) -> usize {
    let mut acc = 0;
    for (i, c) in s.char_indices() {
        if acc >= utf16 {
            return i;
        }
        acc += c.len_utf16();
    }
    s.len()
}

/// Convert a byte offset (clamped, rounded down to a char boundary) into a UTF-16 offset.
pub fn byte_to_utf16(s: &str, byte: usize) -> usize {
    let mut b = byte.min(s.len());
    while !s.is_char_boundary(b) {
        b -= 1;
    }
    s[..b].chars().map(char::len_utf16).sum()
}

/// Drop a marked range that no longer fits the buffer.
pub fn sanitize_marked(text: &str, marked: &mut Option<Range<usize>>) {
    if let Some(m) = marked.as_ref() {
        if m.start > m.end
            || m.end > text.len()
            || !text.is_char_boundary(m.start)
            || !text.is_char_boundary(m.end)
        {
            *marked = None;
        }
    }
}

fn target_range(
    text: &str,
    marked: &Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
) -> Range<usize> {
    if let Some(r) = range_utf16 {
        let a = utf16_to_byte(text, r.start);
        let b = utf16_to_byte(text, r.end).max(a);
        a..b
    } else if let Some(m) = marked.clone() {
        m
    } else {
        text.len()..text.len()
    }
}

fn filtered(
    text: &str,
    range: &Range<usize>,
    new: &str,
    accept: impl Fn(char) -> bool,
    max_chars: usize,
) -> String {
    let kept = text.chars().count() - text[range.clone()].chars().count();
    let room = max_chars.saturating_sub(kept);
    new.chars()
        .filter(|c| !c.is_control() && accept(*c))
        .take(room)
        .collect()
}

/// Commit `new` (replacing `range_utf16`, else the marked text, else appending).
pub fn replace_text(
    text: &mut String,
    marked: &mut Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
    new: &str,
    accept: impl Fn(char) -> bool,
    max_chars: usize,
) {
    sanitize_marked(text, marked);
    let range = target_range(text, marked, range_utf16);
    let ins = filtered(text, &range, new, accept, max_chars);
    text.replace_range(range, &ins);
    *marked = None;
}

/// Replace a range with composing (marked) text.
pub fn replace_and_mark(
    text: &mut String,
    marked: &mut Option<Range<usize>>,
    range_utf16: Option<Range<usize>>,
    new: &str,
    accept: impl Fn(char) -> bool,
    max_chars: usize,
) {
    sanitize_marked(text, marked);
    let range = target_range(text, marked, range_utf16);
    let ins = filtered(text, &range, new, accept, max_chars);
    let start = range.start;
    text.replace_range(range, &ins);
    *marked = if ins.is_empty() {
        None
    } else {
        Some(start..start + ins.len())
    };
}

/// Delete the composing text if any, otherwise the last character.
pub fn backspace(text: &mut String, marked: &mut Option<Range<usize>>) {
    sanitize_marked(text, marked);
    if let Some(m) = marked.take() {
        text.replace_range(m, "");
    } else {
        text.pop();
    }
}

/// Caret position (UTF-16): end of the composing text, else end of the buffer.
pub fn cursor_utf16(text: &str, marked: &Option<Range<usize>>) -> usize {
    let end = marked
        .as_ref()
        .filter(|m| m.end <= text.len())
        .map_or(text.len(), |m| m.end);
    byte_to_utf16(text, end)
}

/// Marked range in UTF-16 offsets.
pub fn marked_utf16(text: &str, marked: &Option<Range<usize>>) -> Option<Range<usize>> {
    let m = marked.as_ref().filter(|m| m.end <= text.len())?;
    Some(byte_to_utf16(text, m.start)..byte_to_utf16(text, m.end))
}

/// Text for a UTF-16 range plus the range actually returned (UTF-16).
pub fn text_for_range(text: &str, range_utf16: Range<usize>) -> (String, Range<usize>) {
    let a = utf16_to_byte(text, range_utf16.start);
    let b = utf16_to_byte(text, range_utf16.end).max(a);
    (
        text[a..b].to_string(),
        byte_to_utf16(text, a)..byte_to_utf16(text, b),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any(c: char) -> bool {
        !c.is_control()
    }

    #[test]
    fn utf16_conversions_handle_cjk_and_surrogates() {
        let s = "a中😀b";
        assert_eq!(utf16_to_byte(s, 0), 0);
        assert_eq!(utf16_to_byte(s, 1), 1);
        assert_eq!(utf16_to_byte(s, 2), 4);
        assert_eq!(utf16_to_byte(s, 4), 8);
        assert_eq!(utf16_to_byte(s, 99), s.len());
        assert_eq!(byte_to_utf16(s, 4), 2);
        assert_eq!(byte_to_utf16(s, 8), 4);
        assert_eq!(byte_to_utf16(s, 5), 2);
    }

    #[test]
    fn ime_composition_then_commit_does_not_duplicate() {
        let mut t = String::from("ab");
        let mut m = None;
        replace_and_mark(&mut t, &mut m, None, "ㄓ", any, 64);
        assert_eq!(t, "abㄓ");
        assert_eq!(marked_utf16(&t, &m), Some(2..3));
        replace_and_mark(&mut t, &mut m, None, "中", any, 64);
        assert_eq!(t, "ab中");
        replace_text(&mut t, &mut m, None, "中文", any, 64);
        assert_eq!(t, "ab中文");
        assert_eq!(m, None);
        assert_eq!(cursor_utf16(&t, &m), 4);
    }

    #[test]
    fn commit_paste_filter_cap_and_backspace() {
        let digits = |c: char| c.is_ascii_digit() || c == ':';
        let mut t = String::new();
        let mut m = None;
        replace_text(&mut t, &mut m, None, "1:3x0\n5", digits, 4);
        assert_eq!(t, "1:30");
        replace_text(&mut t, &mut m, None, "9", digits, 4);
        assert_eq!(t, "1:30");
        backspace(&mut t, &mut m);
        assert_eq!(t, "1:3");
        // Explicit range replacement.
        replace_text(&mut t, &mut m, Some(0..1), "2", digits, 4);
        assert_eq!(t, "2:3");
        // Backspace removes the composing text first.
        replace_and_mark(&mut t, &mut m, None, "45", digits, 8);
        backspace(&mut t, &mut m);
        assert_eq!(t, "2:3");
        let mut e = String::new();
        backspace(&mut e, &mut m);
        assert_eq!(e, "");
    }

    #[test]
    fn stale_marked_range_is_ignored_and_text_for_range_clamps() {
        let mut t = String::from("中");
        let mut m = Some(0..10);
        replace_text(&mut t, &mut m, None, "x", any, 64);
        assert_eq!(t, "中x");
        let (s, r) = text_for_range(&t, 0..9);
        assert_eq!(s, "中x");
        assert_eq!(r, 0..2);
    }
}
