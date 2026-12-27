//! Reads which tests ran, and how they ended, from the output of common test
//! runners. An exit code alone cannot tell "everything passed" from "nothing
//! was tested".

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// Changes whenever the same output is read differently, so that results stored
/// by another version are not compared with new ones.
pub const READING: u32 = 2;

/// Beyond this many names only the totals are compared.
pub const MAX_NAMES: usize = 20_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
}

impl Totals {
    /// Tests that really ran.
    pub fn ran(self) -> u32 {
        self.passed + self.failed
    }

    fn add(&mut self, other: Totals) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.skipped += other.skipped;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TestOutput {
    pub passed: BTreeSet<String>,
    pub failed: BTreeSet<String>,
    pub skipped: BTreeSet<String>,
    /// `None` when no known runner's summary was found.
    pub totals: Option<Totals>,
    /// How many of the passed tests were named one by one. Some runners name
    /// only files, or only slow tests, which differ from one run to the next.
    pub listed: u32,
    /// Files or packages of which only the combined result is given.
    pub files: BTreeSet<String>,
}

impl TestOutput {
    pub fn parse(stdout: &str, stderr: &str) -> Self {
        let mut out = Self::default();
        let mut lines = Lines::default();
        for line in stdout.lines().chain(stderr.lines()) {
            lines.read(&without_colour(line), &mut out);
        }
        out.listed = lines.listed();
        out.totals = lines.totals();
        // A name can be listed again in a summary of failures.
        out.passed.retain(|name| !out.failed.contains(name));
        out
    }

    /// Whether every test that passed is known by name, so that one missing
    /// from `passed` did not pass.
    pub fn names_all(&self) -> bool {
        self.passed.len() < MAX_NAMES
            && match self.totals {
                Some(totals) => self.listed >= totals.passed,
                None => self.listed > 0,
            }
    }

    /// Whether this is the output of a test runner at all.
    pub fn is_recognised(&self) -> bool {
        self.totals.is_some() || !(self.passed.is_empty() && self.failed.is_empty())
    }

    fn note(set: &mut BTreeSet<String>, name: &str) {
        let name = name.trim();
        if !name.is_empty() && set.len() < MAX_NAMES {
            set.insert(name.chars().take(300).collect());
        }
    }
}

#[derive(Default)]
struct Lines {
    sum: Option<Totals>,
    /// Runners that state each number on a line of its own.
    single: Option<Totals>,
    /// unittest prints how many ran before saying how many of them failed.
    unittest_ran: Option<u32>,
    unittest_bad: Totals,
    listed: u32,
    /// How often each name passed: names need not be unique.
    seen: HashMap<String, u32>,
    /// unittest names a test before it runs; what the test prints comes
    /// between that and the result.
    started: Option<String>,
    /// Lines like "✓ Cart (3)": a group in Vitest, elsewhere a test.
    numbered: u32,
    vitest: bool,
}

impl Lines {
    fn listed(&self) -> u32 {
        self.listed + if self.vitest { 0 } else { self.numbered }
    }

    /// Notes a test that is named by itself. The second one of the same name
    /// is a different test, and it has to be noticed if it goes missing.
    fn pass(&mut self, out: &mut TestOutput, name: &str) {
        self.listed += 1;
        let count = self.seen.entry(name.trim().to_string()).or_default();
        *count += 1;
        match *count {
            1 => TestOutput::note(&mut out.passed, name),
            n => TestOutput::note(&mut out.passed, &format!("{} [{n}]", name.trim())),
        }
    }

    fn totals(self) -> Option<Totals> {
        let unittest = self.unittest_ran.map(|ran| Totals {
            passed: ran.saturating_sub(self.unittest_bad.failed + self.unittest_bad.skipped),
            ..self.unittest_bad
        });
        [self.sum, self.single, unittest]
            .into_iter()
            .flatten()
            .reduce(|mut a, b| {
                a.add(b);
                a
            })
    }

    fn read(&mut self, line: &str, out: &mut TestOutput) {
        let text = line.trim();
        if text.is_empty() {
            return;
        }
        self.cargo(text, out);
        self.pytest(text, out);
        self.javascript(text, out);
        self.unittest(text, out);
        self.go(line, out);
    }

    fn cargo(&mut self, text: &str, out: &mut TestOutput) {
        if let Some(rest) = text.strip_prefix("test result: ") {
            self.sum_words(rest, &[';', '.']);
        } else if let Some((name, end)) = text
            .strip_prefix("test ")
            .and_then(|t| t.rsplit_once(" ... "))
        {
            let name = name.trim_end_matches(" - should panic");
            match end.split([' ', ',']).next().unwrap_or_default() {
                "ok" => self.pass(out, name),
                "FAILED" => TestOutput::note(&mut out.failed, name),
                "ignored" => TestOutput::note(&mut out.skipped, name),
                _ => {}
            }
        }
    }

    fn pytest(&mut self, text: &str, out: &mut TestOutput) {
        for (word, good) in [("PASSED ", true), ("FAILED ", false), ("ERROR ", false)] {
            if let Some(rest) = text.strip_prefix(word)
                && (rest.contains("::")
                    || rest.split(" - ").next().is_some_and(|p| p.ends_with(".py")))
            {
                let name = rest.split(" - ").next().unwrap_or(rest);
                if good {
                    self.pass(out, name);
                } else {
                    TestOutput::note(&mut out.failed, name);
                }
            }
        }
        // "=== 1 failed, 2 passed in 0.12s ===", with or without the bars.
        let summary = text.trim_matches(['=', ' ']);
        if let Some((counts, time)) = summary.rsplit_once(" in ")
            && time.starts_with(|c: char| c.is_ascii_digit())
            && (counts == "no tests ran" || counts.starts_with(|c: char| c.is_ascii_digit()))
        {
            if counts == "no tests ran" {
                self.sum.get_or_insert_default();
            }
            self.sum_words(counts, &[',']);
        }
    }

    fn javascript(&mut self, text: &str, out: &mut TestOutput) {
        // node:test, on lines of their own: "ℹ pass 3" or "# pass 3".
        if let Some(rest) = text.strip_prefix("ℹ ").or_else(|| text.strip_prefix("# "))
            && let Some((word, count)) = rest.split_once(' ')
            && let Ok(count) = count.trim().parse::<u32>()
            && matches!(
                word,
                "tests" | "pass" | "fail" | "cancelled" | "skipped" | "todo"
            )
        {
            let totals = self.single.get_or_insert_default();
            match word {
                "pass" => totals.passed += count,
                "fail" | "cancelled" => totals.failed += count,
                "skipped" | "todo" => totals.skipped += count,
                _ => {}
            }
            return;
        }
        self.vitest |= text.starts_with("Test Files ");
        // Jest and Vitest: "Tests:  1 failed, 2 passed, 3 total" and
        // "Tests  1 failed | 2 passed (3)".
        if let Some(rest) = text.strip_prefix("Tests")
            && rest.starts_with([':', ' '])
            && rest.contains(|c: char| c.is_ascii_digit())
        {
            self.sum_words(rest.trim_start_matches(':'), &[',', '|']);
            return;
        }
        // Mocha: "3 passing (5ms)".
        let mut words = text.split(' ');
        if let (Some(Ok(count)), Some(word)) = (words.next().map(str::parse::<u32>), words.next())
            && matches!(word, "passing" | "failing" | "pending")
            && words.next().is_none_or(|w| w.starts_with('('))
        {
            let sum = self.sum.get_or_insert_default();
            match word {
                "passing" => sum.passed += count,
                "failing" => sum.failed += count,
                _ => sum.skipped += count,
            }
            return;
        }
        for (marks, set) in [
            (["✖ ", "✕ ", "× "], &mut out.failed),
            (["﹣ ", "○ ", "↓ "], &mut out.skipped),
        ] {
            if let Some(rest) = marks.iter().find_map(|m| text.strip_prefix(m)) {
                if !rest.ends_with(':') {
                    TestOutput::note(set, without_timing(rest));
                }
                return;
            }
        }
        if let Some(rest) = ["✔ ", "✓ ", "√ "].iter().find_map(|m| text.strip_prefix(m)) {
            let name = without_timing(rest);
            match group(rest) {
                _ if rest.ends_with(':') => {}
                Some(Group::File) => {
                    TestOutput::note(&mut out.passed, name);
                    TestOutput::note(&mut out.files, name);
                }
                // Vitest gives the path only with individual tests.
                Some(Group::Numbered) if !rest.contains(" > ") => {
                    TestOutput::note(&mut out.passed, name);
                    self.numbered += 1;
                }
                _ => self.pass(out, name),
            }
            return;
        }
        if let Some(name) = text.strip_prefix("● ").filter(|n| n.contains(" › ")) {
            TestOutput::note(&mut out.failed, name);
        } else if let Some(name) = text.strip_prefix("FAIL ").map(str::trim)
            && name.contains('.')
            && !name.contains('\t')
        {
            TestOutput::note(&mut out.failed, without_timing(name));
        } else if let Some(name) = text.strip_prefix("PASS ").map(str::trim)
            && name.contains('.')
        {
            TestOutput::note(&mut out.passed, without_timing(name));
            TestOutput::note(&mut out.files, without_timing(name));
        }
        // TAP: "ok 1 - name" and "not ok 1 - name".
        let (good, rest) = match (text.strip_prefix("not ok "), text.strip_prefix("ok ")) {
            (Some(rest), _) => (false, rest),
            (_, Some(rest)) => (true, rest),
            _ => return,
        };
        if let Some((number, name)) = rest.split_once(" - ")
            && number.parse::<u32>().is_ok()
        {
            let title = name.split(" # ").next().unwrap_or(name);
            match good {
                true if rest.contains("# SKIP") => TestOutput::note(&mut out.skipped, title),
                true => self.pass(out, title),
                false => TestOutput::note(&mut out.failed, title),
            }
        }
    }

    fn unittest(&mut self, text: &str, out: &mut TestOutput) {
        if let Some(rest) = text.strip_prefix("Ran ")
            && let Some((count, rest)) = rest.split_once(' ')
            && rest.starts_with("test")
            && let Ok(count) = count.parse::<u32>()
        {
            self.unittest_ran = Some(self.unittest_ran.unwrap_or(0) + count);
        }
        // With `-v`: "test_x (tests.test_a.Sums.test_x) ... ok". Failures are
        // named again below.
        let (name, end) = match text.split_once(" ...") {
            Some((name, end)) if !text.starts_with("test ") => (name, end.trim()),
            _ => ("", text),
        };
        if !name.is_empty() {
            self.started = Some(name.to_string());
        }
        if end == "ok" {
            if let Some(name) = self.started.take() {
                self.pass(out, &name);
            }
        } else if !name.is_empty() && end.starts_with("skipped ") {
            TestOutput::note(&mut out.skipped, name);
        }
        let name = ["FAIL: ", "ERROR: "]
            .iter()
            .find_map(|p| text.strip_prefix(p));
        if let Some(name) = name.filter(|n| n.ends_with(')') && n.contains(" (")) {
            TestOutput::note(&mut out.failed, name);
        }
        let list = ["FAILED (", "OK ("]
            .iter()
            .find_map(|p| text.strip_prefix(p));
        for (key, count) in list
            .into_iter()
            .flat_map(|l| l.trim_end_matches(')').split(", "))
            .filter_map(|part| part.split_once('='))
        {
            let count = count.parse().unwrap_or(0);
            match key {
                "failures" | "errors" => self.unittest_bad.failed += count,
                "skipped" => self.unittest_bad.skipped += count,
                _ => {}
            }
        }
    }

    /// Adds counts like "2 passed, 1 failed"; other text is left alone.
    fn sum_words(&mut self, text: &str, separators: &[char]) {
        for part in text.split(separators) {
            let mut words = part.split_whitespace();
            let (Some(Ok(count)), Some(word)) = (words.next().map(str::parse::<u32>), words.next())
            else {
                continue;
            };
            let found = match word {
                "passed" => (count, 0, 0),
                "failed" | "error" | "errors" => (0, count, 0),
                "skipped" | "ignored" | "todo" | "xfailed" | "deselected" => (0, 0, count),
                _ => continue,
            };
            self.sum.get_or_insert_default().add(Totals {
                passed: found.0,
                failed: found.1,
                skipped: found.2,
            });
        }
    }

    /// Go reports packages, and without `-v` only those tests that fail.
    fn go(&mut self, line: &str, out: &mut TestOutput) {
        let mut fields = line.split('\t').map(str::trim);
        match (fields.next(), fields.next()) {
            (Some("ok"), Some(package)) if !line.contains("[no tests to run]") => {
                TestOutput::note(&mut out.passed, package);
                TestOutput::note(&mut out.files, package);
            }
            (Some("FAIL"), Some(package)) => TestOutput::note(&mut out.failed, package),
            _ => {}
        }
        let text = line.trim();
        if let Some(name) = text.strip_prefix("--- FAIL: ") {
            TestOutput::note(&mut out.failed, without_timing(name));
        } else if let Some(name) = text.strip_prefix("--- PASS: ") {
            self.pass(out, without_timing(name));
        }
    }
}

enum Group {
    /// "src/cart.test.ts (3 tests) 5ms"
    File,
    /// "Cart (3)"
    Numbered,
}

/// Whether a line with a tick stands for several tests.
fn group(rest: &str) -> Option<Group> {
    let mut rest = rest.trim();
    // "(0.5ms)" and "(3 ms)" are durations; "5ms" may follow the count.
    if let Some((before, last)) = rest.rsplit_once(' ')
        && !last.ends_with(')')
        && last.starts_with(|c: char| c.is_ascii_digit())
    {
        rest = before.trim_end();
    }
    let (_, count) = rest.strip_suffix(')')?.rsplit_once(" (")?;
    let (number, word) = count.split_once(' ').unwrap_or((count, ""));
    number.parse::<u32>().ok()?;
    match word {
        "" => Some(Group::Numbered),
        _ if word.starts_with("test") => Some(Group::File),
        _ => None,
    }
}

/// Removes a duration or test count from the end of a name, since these change
/// from one run to the next.
fn without_timing(name: &str) -> &str {
    let mut name = name.trim();
    loop {
        let before = name;
        // Vitest: "adds 5ms (retry x1)".
        if let Some((rest, _)) = name.rsplit_once(" (retry x") {
            name = rest.trim_end();
        }
        if let Some((rest, last)) = name.rsplit_once(' ') {
            let number = last.trim_end_matches("ms").trim_end_matches('s');
            if number.len() < last.len() && number.parse::<f64>().is_ok() {
                name = rest.trim_end();
            }
        }
        if let Some((rest, last)) = name.rsplit_once(" (")
            && last.ends_with(')')
            && last.starts_with(|c: char| c.is_ascii_digit())
        {
            name = rest.trim_end();
        }
        if name == before {
            return name;
        }
    }
}

fn without_colour(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, passed: &[&str], failed: &[&str], totals: (u32, u32, u32)) {
        let got = TestOutput::parse(text, "");
        let list = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
        assert_eq!(list(&got.passed), passed, "{text}");
        assert_eq!(list(&got.failed), failed, "{text}");
        let t = got.totals.unwrap_or_else(|| panic!("no totals in {text}"));
        assert_eq!((t.passed, t.failed, t.skipped), totals, "{text}");
    }

    #[test]
    fn reads_the_common_runners() {
        check(
            "test a::one ... ok\ntest a::two ... FAILED\ntest three ... ignored\n\
             test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\
             test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
            &["a::one"],
            &["a::two"],
            (1, 1, 1),
        );
        check(
            "PASSED tests/test_a.py::test_x\nFAILED tests/test_a.py::test_y - assert 1 == 2\n\
             ==== 1 failed, 1 passed, 2 skipped in 0.05s ====",
            &["tests/test_a.py::test_x"],
            &["tests/test_a.py::test_y"],
            (1, 1, 2),
        );
        check(
            "✔ adds (0.5ms)\n\u{1b}[31m✖ sums every price (1.61ms)\u{1b}[39m\nℹ tests 2\nℹ pass 1\nℹ fail 1\n\
             ℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n✖ failing tests:\n✖ sums every price (1.61ms)",
            &["adds"],
            &["sums every price"],
            (1, 1, 0),
        );
        check(
            "ok 1 - adds\nnot ok 2 - subtracts\nok 3 - later # SKIP\n# pass 1\n# fail 1\n# skipped 1",
            &["adds"],
            &["subtracts"],
            (1, 1, 1),
        );
        check(
            " ✓ src/a.test.ts (3 tests) 5ms\n FAIL  src/b.test.ts > sums\n Test Files  1 failed | 1 passed (2)\n\
             \x20     Tests  1 failed | 3 passed (4)",
            &["src/a.test.ts"],
            &["src/b.test.ts > sums"],
            (3, 1, 0),
        );
        check(
            "FAIL src/b.test.js\n  ● maths › sums\nPASS src/a.test.js\nTests:       1 failed, 2 passed, 3 total",
            &["src/a.test.js"],
            &["maths › sums", "src/b.test.js"],
            (2, 1, 0),
        );
        check(
            "  ✔ adds\n  1) subtracts\n\n  1 passing (5ms)\n  1 failing",
            &["adds"],
            &[],
            (1, 1, 0),
        );
        check(
            "FAIL: test_y (t.T.test_y)\nRan 3 tests in 0.001s\nFAILED (failures=1, skipped=1)",
            &[],
            &["test_y (t.T.test_y)"],
            (1, 1, 1),
        );
    }

    #[test]
    fn it_is_known_whether_every_test_was_named() {
        let read = |text: &str| TestOutput::parse(text, "");
        let vitest = " ✓ test/store.test.ts (3 tests) 900ms\n   ✓ Store (3)\n     ✓ evicts old entries 422ms\n";
        let end = " Test Files  1 passed (1)\n      Tests  3 passed (3)";
        for (text, all) in [
            // Vitest names slow tests only, unless it is told otherwise.
            (format!("{vitest}{end}"), false),
            (
                format!(" ✓ test/a.test.ts > Store > a 1ms\n ✓ test/a.test.ts > Store > b (2)\n ✓ test/a.test.ts > c 400ms\n{end}"),
                true,
            ),
            ("PASS src/a.test.js\nTests:       2 passed, 2 total".into(), false),
            ("PASS src/a.test.js\n  ✓ adds (3 ms)\n  ✓ page (2)\nTests:       2 passed, 2 total".into(), true),
            ("✔ adds (0.5ms)\n✔ page (2) (1.5ms)\nℹ pass 2\nℹ fail 0".into(), true),
            ("test a ... ok\ntest a ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored".into(), true),
            ("Ran 3 tests in 0.001s\n\nOK".into(), false),
            ("test_x (t.T.test_x) ... ok\ntest_y (t.T.test_y)\nSays what it does. ... ok\ntest_z (t.T.test_z) ... skipped 'no'\nRan 3 tests in 0.001s\n\nOK (skipped=1)".into(), true),
            ("test_x (t.T.test_x) ... what it prints\nok\nRan 1 test in 0.001s\n\nOK".into(), true),
            ("PASSED t.py::a\n==== 2 passed in 0.05s ====".into(), false),
            ("ok  \texample.com/a\t0.1s".into(), false),
            ("--- PASS: TestSum (0.00s)\nok  \texample.com/a\t0.1s".into(), true),
            ("done".into(), false),
        ] {
            assert_eq!(read(&text).names_all(), all, "{text}");
        }
        // Two tests of the same name are two tests.
        let twice = read("test a ... ok\ntest a ... ok\ntest result: ok. 2 passed; 0 failed");
        assert_eq!(twice.passed.len(), 2);
        let files = read(&format!("{vitest}{end}")).files;
        assert_eq!(files.iter().collect::<Vec<_>>(), ["test/store.test.ts"]);
    }

    #[test]
    fn reads_go_packages_without_inventing_totals() {
        let got = TestOutput::parse(
            "--- FAIL: TestSum (0.00s)\nFAIL\nFAIL\texample.com/a\t0.1s\nok  \texample.com/b\t0.2s\n?   \texample.com/c\t[no test files]",
            "",
        );
        assert!(got.failed.contains("TestSum") && got.failed.contains("example.com/a"));
        assert_eq!(got.passed.iter().collect::<Vec<_>>(), ["example.com/b"]);
        assert_eq!(got.totals, None);
    }

    #[test]
    fn output_without_tests_is_not_mistaken_for_tests() {
        for text in [
            "",
            "compiled in 3 files",
            "error: aborting due to 2 previous errors",
            "# chapter 3",
            "Tests finished in 5",
            "ok",
        ] {
            assert_eq!(TestOutput::parse(text, ""), TestOutput::default(), "{text}");
        }
        assert_eq!(
            TestOutput::parse("===== no tests ran in 0.01s =====", "").totals,
            Some(Totals::default())
        );
    }
}
