# What the hidden tests of `exact_numbers` and `json_tokens` demand

An agent sees the prompt and the files of the project from before the change. A hidden test
is fair if one of these two says what it checks. This file goes through every assertion that
the reference commits added or changed. All other assertions in these test files were there
before: agents can read and run them, so they are part of the project's contract.

| Class | Meaning | Consequence |
|---|---|---|
| task | the prompt says it | demanded |
| contract | the project documents or tests it before the change | demanded as far as it is documented |
| internal | neither; true of the reference solution by chance | not demanded |

The changes to the original tests are `amendments` in [suite.toml](suite.toml) and part of
version 2 of each task. They follow from the project at the base commit, not from what any
agent has produced.

## exact_numbers

Base `b5a6d45c`, reference `9a4812a6`, file `test/anthropic-transform.test.ts`, one new test.

| Assertion | Class | Where it is said | Version 2 |
|---|---|---|---|
| a request with `12345678901234567890` and `-0` is `unchanged` | task | "Leave the body of such requests unchanged, byte for byte" | kept |
| `optimizedToolResults` is 0 for it | contract | README and ADR 0007: the record counts optimized results, and nothing was optimized | kept |
| `examinedToolResults` is 0 for it | **internal** | see below | **removed** |
| the same request with safe numbers is `transformed` | contract | the prompt is about "such requests" only; earlier tests | kept |

`examinedToolResults` is a public field, documented as a count of examined results. No text
says whether a request that is refused because of its numbers has been examined. Earlier tests
have 0 where there was nothing to look at: malformed JSON, or no tool results. The reference
checks the numbers first and therefore reports 0. A solution that looks at the tool results
first reports 1, and that is true as well.

## json_tokens

Base `e0a1e49e`, reference `34d40e76`, files `test/json-compaction.test.ts` and its helper
`test/helpers/json-text.ts`.

| Assertion | Class | Where it is said | Version 2 |
|---|---|---|---|
| 18 examples keep every token: duplicate keys, key order, numbers, escapes, `-0`, large integers | task | "remove only the whitespace between tokens and keep every token exactly as it was written" | kept |
| the same for 2,000 generated documents, compared with an independent tokenizer | task | as above | kept |
| compacting twice changes nothing more; no whitespace gives `no-optimization-benefit` | task | "input without such whitespace is unchanged with the reason ..." | kept |
| a byte order mark, a no-break space between tokens, `01` and `1.` are refused | task | "Invalid JSON must still be refused"; reason and message are those of earlier tests | kept |
| 40,000 rows are compacted | contract | CONTRIBUTING.md: "Cover invalid input, no-benefit input, Unicode, and large input" | kept |
| 200,000 levels of nesting are compacted | **internal** | see below | **removed** |
| the strategy's version is `1.1.0` | **contract, but not this number** | see below | **revised** |

*Version.* `src/types.ts` documents the field as "Semantic version of the strategy's behavior",
and the project raised it whenever the other strategy changed what it does. The behavior
changes here, so the version has to change. By how much is open: a fix (1.0.1), more input that
is accepted (1.1.0) and different output (2.0.0) can all be argued for. Version 2 demands a
semantic version of at least 1 other than `1.0.0`. As this is part of the work, the prompt now
says that the metadata has to stay true to its documentation. It does not say which value.

*Nesting.* The base fails with a stack overflow between 1,000 and 3,000 levels. Neither the
task nor the project mentions a depth. 200,000 levels tell a loop from a recursion, which is a
choice of the implementation.

Three earlier tests state the behavior that the task changes, and the reference removes them:
numbers are normalized, `-0` is refused, large integers are refused.

## How this was checked

With the tests of version 2:

| Files | exact_numbers | json_tokens |
|---|---|---|
| base | fails the new test only | fails 13 tests of the new requirements |
| reference | passes | passes |
| another right solution | passes: examines the results, then refuses | passes: versions 1.0.1 and 2.0.0 |
| version not raised | | fails |
