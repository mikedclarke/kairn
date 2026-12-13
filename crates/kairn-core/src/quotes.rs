//! A guard against a save that changes nothing but quote style. Some text
//! paths on iOS turn straight quotes into typographic ones across a whole
//! note; written back, that reads as an edit of every such line and crosses
//! edits made on other devices. Notes keep the quotes they were written
//! with unless a line changes in some other way too.

use std::collections::HashMap;

const CURLY: [char; 4] = ['\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}'];

fn straighten(line: &str) -> String {
    line.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            c => c,
        })
        .collect()
}

/// `new` with each line whose only difference from a line of `base` is
/// straight quotes turned typographic put back as `base` has it; `None`
/// when no line needed it. Lines with any other change, and quotes typed
/// fresh on new lines, are left as they are.
pub fn keep_quote_style(base: &str, new: &str) -> Option<String> {
    let mut originals: HashMap<String, &str> = HashMap::new();
    for line in base.split('\n') {
        if !line.contains(CURLY) {
            originals.entry(straighten(line)).or_insert(line);
        }
    }
    let mut restored = false;
    let lines: Vec<&str> = new
        .split('\n')
        .map(|line| {
            if !line.contains(CURLY) {
                return line;
            }
            match originals.get(&straighten(line)) {
                Some(original) if *original != line => {
                    restored = true;
                    original
                }
                _ => line,
            }
        })
        .collect();
    restored.then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_lines_that_only_gained_curly_quotes() {
        let base = "* ask Barry whether 'home start' stands\n- Mike's \"quoted\" line\n* plain\n";
        let curled = "* ask Barry whether \u{2018}home start\u{2019} stands\n- Mike\u{2019}s \u{201c}quoted\u{201d} line\n* plain\n";
        assert_eq!(keep_quote_style(base, curled).as_deref(), Some(base));
    }

    #[test]
    fn leaves_real_edits_and_new_lines_alone() {
        let base = "* Mike's task\n";
        // Another change on the line: the user's version stands.
        let edited = "* Mike\u{2019}s task, done today\n";
        assert_eq!(keep_quote_style(base, edited), None);
        // A new line typed with typographic quotes is not touched.
        let added = "* Mike's task\n* Simon\u{2019}s call\n";
        assert_eq!(keep_quote_style(base, added), None);
        // Nothing curly at all.
        assert_eq!(keep_quote_style(base, "* Mike's task\n* more\n"), None);
    }

    #[test]
    fn keeps_quotes_the_base_already_had_and_line_endings() {
        // A line written with typographic quotes stays typographic.
        let base = "* Simon\u{2019}s call\r\n* Barry's job\r\n";
        let new = "* Simon\u{2019}s call\r\n* Barry\u{2019}s job\r\n";
        assert_eq!(
            keep_quote_style(base, new).as_deref(),
            Some("* Simon\u{2019}s call\r\n* Barry's job\r\n")
        );
    }

    #[test]
    fn mixed_edit_restores_only_the_untouched_lines() {
        let base = "* one 'a'\n* two 'b'\n";
        let new = "* one \u{2018}a\u{2019}\n* two \u{2018}b\u{2019} and more\n* three\n";
        assert_eq!(
            keep_quote_style(base, new).as_deref(),
            Some("* one 'a'\n* two \u{2018}b\u{2019} and more\n* three\n")
        );
    }
}
