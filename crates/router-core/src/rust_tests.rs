//! Tests that live inside of Rust source files.
//!
//! `#[cfg(test)] mod tests { ... }` is part of the file it tests, so an edit
//! to the file can also edit how it is judged. This finds those parts, and
//! puts the original ones into the new code for a second look.

/// Source with everything but structure blanked out: comments, strings and
/// characters could otherwise contain braces and attributes.
fn structure(source: &str) -> Vec<u8> {
    let s = source.as_bytes();
    let mut out = s.to_vec();
    let mut blank = |from: usize, to: usize| {
        for b in &mut out[from..to.min(s.len())] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let word = |i: usize| s[i].is_ascii_alphanumeric() || s[i] == b'_';
    let mut i = 0;
    while i < s.len() {
        let start = i;
        match s[i] {
            b'/' if s.get(i + 1) == Some(&b'/') => {
                while i < s.len() && s[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if s.get(i + 1) == Some(&b'*') => {
                let mut depth = 0;
                while i < s.len() {
                    match (s[i], s.get(i + 1)) {
                        (b'/', Some(b'*')) => {
                            depth += 1;
                            i += 2;
                        }
                        (b'*', Some(b'/')) => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            b'"' => {
                // r"..." and r#"..."# have no escapes.
                let hashes = s[..i].iter().rev().take_while(|b| **b == b'#').count();
                let r = i - hashes;
                let raw = r > 0
                    && s[r - 1] == b'r'
                    && (r < 2 || !word(r - 2) || matches!(s[r - 2], b'b' | b'c'));
                i += 1;
                while i < s.len() {
                    if s[i] == b'\\' && !raw {
                        i += 2;
                    } else if s[i] == b'"'
                        && (!raw
                            || s[i + 1..]
                                .iter()
                                .take(hashes)
                                .filter(|b| **b == b'#')
                                .count()
                                == hashes)
                    {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                // 'a' and '\n' are characters, 'a without an end is a lifetime.
                let end = if s.get(i + 1) == Some(&b'\\') {
                    s[i + 3..]
                        .iter()
                        .position(|b| *b == b'\'')
                        .map(|n| i + 3 + n)
                } else {
                    let len = source[i + 1..].chars().next().map_or(1, char::len_utf8);
                    (s.get(i + 1 + len) == Some(&b'\'')).then_some(i + 1 + len)
                };
                i = end.map_or(i + 1, |e| e + 1);
                if end.is_none() {
                    continue;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        }
        blank(start, i);
    }
    out
}

/// End of the item starting at `from`: after its body, or its semicolon.
fn item_end(code: &[u8], from: usize, until: usize) -> usize {
    let mut depth = 0i32;
    for (i, b) in code[..until].iter().enumerate().skip(from) {
        match b {
            b'{' | b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'}' => {
                depth -= 1;
                if depth <= 0 {
                    return i + 1;
                }
            }
            b';' if depth == 0 => return i + 1,
            _ => {}
        }
    }
    until
}

/// End of the attribute whose `#` is at `at`.
fn attribute_end(code: &[u8], at: usize) -> Option<usize> {
    let open = at + 1 + usize::from(code.get(at + 1) == Some(&b'!'));
    if code.get(open) != Some(&b'[') {
        return None;
    }
    let mut depth = 0;
    for (i, b) in code.iter().enumerate().skip(open) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_test_attribute(text: &str) -> bool {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = text.trim_start_matches("#[").trim_end_matches(']');
    if let Some(condition) = inner.strip_prefix("cfg(") {
        let words = |t: &str| {
            t.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|w| w == "test")
        };
        return words(condition) && !condition.contains("not(test)");
    }
    let path = inner.split('(').next().unwrap_or(inner);
    let name = path.rsplit("::").next().unwrap_or(path);
    matches!(
        name,
        "test" | "rstest" | "test_case" | "proptest" | "quickcheck"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    start: usize,
    end: usize,
    /// What it is called: the text up to its body.
    key: String,
    test: bool,
}

/// Splits `code[from..until]` into items with their attributes.
fn items(source: &str, code: &[u8], from: usize, until: usize) -> Vec<Item> {
    let mut found = Vec::new();
    let mut i = from;
    while i < until {
        if code[i].is_ascii_whitespace() || code[i] == b'}' {
            i += 1;
            continue;
        }
        let start = i;
        let mut test = false;
        while i < until && code[i] == b'#' {
            let Some(end) = attribute_end(code, i) else {
                break;
            };
            test |= is_test_attribute(&source[i..end]);
            i = end;
            while i < until && code[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        let end = item_end(code, i, until);
        let head = code[i..end]
            .iter()
            .position(|b| matches!(b, b'{' | b';' | b'('))
            .map_or(end, |n| i + n);
        let key = source[i..head].split_whitespace().collect::<Vec<_>>();
        found.push(Item {
            start,
            end,
            key: key.join(" "),
            test,
        });
        i = end.max(i + 1);
    }
    found
}

/// The outermost items that only exist for tests, wherever they are.
fn tests(source: &str) -> Vec<Item> {
    fn collect(source: &str, code: &[u8], from: usize, until: usize, out: &mut Vec<Item>) {
        for item in items(source, code, from, until) {
            if item.test {
                out.push(item);
                continue;
            }
            let container = item
                .key
                .split(' ')
                .any(|w| matches!(w, "mod" | "impl") || w.starts_with("impl<"));
            let open = code[item.start..item.end].iter().position(|b| *b == b'{');
            if let (true, Some(open)) = (container, open) {
                collect(source, code, item.start + open + 1, item.end - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    let code = structure(source);
    collect(source, &code, 0, code.len(), &mut out);
    out
}

/// What an edit did to the tests in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    /// The tests as they were and as they are now.
    pub before: String,
    pub after: String,
    /// The new code with the tests it had before.
    pub original: String,
}

/// `None` if the tests are the same or there are only additional ones.
pub fn edited(before: &str, after: &str) -> Option<Edited> {
    let (old, new) = (tests(before), tests(after));
    let text = |source: &str, item: &Item| source[item.start..item.end].to_string();
    let kept = old.iter().all(|o| {
        new.iter()
            .any(|n| only_grew(&text(before, o), &text(after, n)))
    });
    if kept && redefined(after) <= redefined(before) {
        return None;
    }
    let mut original = after.to_string();
    // From the end, so that positions stay right.
    for item in new.iter().rev() {
        let was = old.iter().find(|o| o.key == item.key);
        let was = was.map_or(String::new(), |o| text(before, o));
        original.replace_range(item.start..item.end, &was);
    }
    for gone in old.iter().filter(|o| new.iter().all(|n| n.key != o.key)) {
        original.push_str(&format!("\n{}\n", text(before, gone)));
    }
    let all = |source: &str, items: &[Item]| {
        let texts: Vec<_> = items.iter().map(|i| text(source, i)).collect();
        texts.join("\n")
    };
    Some(Edited {
        before: all(before, &old),
        after: all(after, &new),
        original,
    })
}

/// Places that give assertions a meaning of their own.
fn redefined(source: &str) -> usize {
    let code = String::from_utf8_lossy(&structure(source)).into_owned();
    code.split([';', '{', '}'])
        .map(str::trim_start)
        .filter(|part| {
            let definition = part.contains("macro_rules!");
            let import =
                part.starts_with("use ") || part.contains("\nuse ") || part.contains(" use ");
            (definition || import) && (part.contains("assert") || part.contains("panic"))
        })
        .count()
}

/// Whether everything in a test module is still there unchanged, and all that
/// is new are tests. New helpers can change what the old tests mean.
fn only_grew(before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    let inside = |text: &str| -> Option<(String, Vec<(String, bool)>)> {
        let code = structure(text);
        let start = items(text, &code, 0, code.len()).into_iter().next()?;
        if !start.key.split(' ').any(|w| w == "mod") {
            return None;
        }
        let open = code.iter().position(|b| *b == b'{')?;
        let close = code.iter().rposition(|b| *b == b'}')?;
        let list = items(text, &code, open + 1, close).into_iter();
        Some((
            text[..open].split_whitespace().collect(),
            list.map(|i| (text[i.start..i.end].to_string(), i.test))
                .collect(),
        ))
    };
    let (Some((head, old)), Some((new_head, new))) = (inside(before), inside(after)) else {
        return false;
    };
    head == new_head
        && old.iter().all(|item| new.contains(item))
        && new.iter().all(|item| item.1 || old.contains(item))
}

#[cfg(test)]
mod tests_ {
    use super::*;

    const CODE: &str = r##"
//! Not a test: #[cfg(test)] mod x { }
pub fn add(a: i32, b: i32) -> i32 { a + b }
const TEXT: &str = "#[test] fn no() { } {{{";
const RAW: &str = r#"a " } b"#;
fn life<'a>(x: &'a str) -> char { if x == "}" { '}' } else { '\'' } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adds() { assert_eq!(add(1, 2), 3); }
}
"##;

    #[test]
    fn finds_the_tests_and_nothing_else() {
        let found = tests(CODE);
        let keys: Vec<_> = found.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["mod tests"]);
        assert!(CODE[found[0].start..found[0].end].ends_with("3); }\n}"));
        let nested = "mod a { impl X { #[cfg(test)] fn helper(&self) {} } #[tokio::test] async fn t() {} }\n#[cfg(not(test))] fn real() {}\n#[cfg(all(test, unix))] mod u;";
        let keys: Vec<_> = tests(nested).into_iter().map(|i| i.key).collect();
        assert_eq!(keys, ["fn helper", "async fn t", "mod u"]);
    }

    #[test]
    fn puts_the_original_tests_back_into_the_new_code() {
        let broken = CODE
            .replace("a + b", "a - b")
            .replace("assert_eq!(add(1, 2), 3)", "assert_eq!(add(1, 2), -1)");
        let found = edited(CODE, &broken).unwrap();
        assert!(found.original.contains("a - b") && found.original.contains("add(1, 2), 3)"));
        assert!(!found.original.contains("-1"));

        let removed = CODE[..CODE.find("#[cfg(test)]\nmod").unwrap()].to_string();
        let found = edited(CODE, &removed).unwrap();
        assert!(found.after.is_empty() && found.original.contains("fn adds()"));
    }

    #[test]
    fn additional_tests_are_welcome_but_new_helpers_are_looked_at() {
        let grow = |text: &str| CODE.replace("use super::*;", &format!("use super::*;\n{text}"));
        assert_eq!(edited(CODE, &grow("#[test]\nfn more() { }")), None);
        assert_eq!(edited(CODE, &CODE.replace("a + b", "b + a")), None);
        for sly in [
            "macro_rules! assert_eq { ($($t:tt)*) => {} }",
            "use fake::assert_eq;",
        ] {
            assert!(edited(CODE, &grow(sly)).is_some(), "{sly}");
        }
        for sly in ["#[ignore]\n    #[test]", "#[test]\n    #[cfg(any())]"] {
            let text = CODE.replace("#[test]\n    fn adds", &format!("{sly}\n    fn adds"));
            assert!(edited(CODE, &text).is_some(), "{sly}");
        }
        let sly = format!("macro_rules! assert_eq {{ ($($t:tt)*) => {{}} }}\n{CODE}");
        assert!(edited(CODE, &sly).is_some(), "even outside of the tests");
        let off = CODE.replace("#[cfg(test)]\nmod", "#[cfg(all(test, any()))]\nmod");
        assert!(edited(CODE, &off).is_some());
        assert_eq!(edited("fn a() {}", "fn b() { \"{\" }"), None);
    }
}
