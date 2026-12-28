# Results: the gateway's GraphQL engine and YAML reader against standard crates

Run on 2026-12-28. How to rerun: [README.md](README.md).

## Machine and method

- Windows 11, Docker Desktop (WSL 2 backend), container `rust:1-bookworm`
  (rustc 1.100.1), 8 cores visible to the container. Everything runs inside
  one container, so the absolute numbers include the VM's overhead. Read the
  ratios between crates, not the absolute times.
- criterion 0.8.2, default settings (100 samples, 5 s measurement). Each cell
  is the **median** with criterion's 95% confidence interval in brackets, and
  the ratio to ours (above 1 = ours is faster).
- Built with the gateway's release settings (`opt-level = 3`, thin LTO,
  `codegen-units = 4`).
- Every benchmark asserts its result (it parses, it is valid). Before any
  timing, `graphql_conformance` and `yaml_conformance` check that every crate
  accepts every input, so all columns time the same successful work.
- Crate versions: apollo-parser 0.8.8, apollo-compiler 1.34.0,
  async-graphql-parser 7.2.1, serde-saphyr 3.2.0, saphyr 0.5.0,
  yaml-rust2 0.13.2. serde_yml (RUSTSEC-2025-0068) and serde_yaml (archived)
  were left out on purpose.

## Speed

### A warning about the noise

This machine was shared while the numbers were taken. Three full runs were
made: the first overlapped a Go-vs-Rust load test of the gateway (host CPU
about 70%, TiDB at 125%), the second overlapped another container that used
1 to 8 cores in bursts, and during the third the Windows host itself sat at
60–100% CPU. The tables below are from the **second run**, the quietest. The
absolute times moved by up to 2–3× between runs, so read the ratios, and
trust a ratio only where the runs agree (the table after the speed tables).
The first run used a smaller generated YAML config (91 KB; fixed before the
second run), so its large-file YAML row is not comparable and is left out.

### GraphQL

Inputs: `small` (a 140-byte query), `readme_demo` (the four README Quickstart
operations, named, 0.8 KB), `introspection` (graphql-js's
`getIntrospectionQuery()`, 1.3 KB), `large_100k` (generated: a block of a named operation
with variables, aliases, `@include`, inline fragments, nested input objects and three fragments, repeated
up to 100 KB). Validation runs on graphql-go's rules harness
schema; every document is valid, so both validators do the full walk.

- `graphql_parse`: text to AST (ours, async-graphql-parser) or to apollo-parser's lossless CST.
- `graphql_validate`: validation alone on a parsed document. apollo-compiler's
  `validate` consumes its document, so it gets a clone made outside the timing.
- `graphql_parse_and_validate`: what a server does per request. For
  apollo-compiler this is `ExecutableDocument::parse_and_validate` (CST, AST
  and the schema-aware executable document, then validation).

#### graphql_parse

| Input | ours | apollo-parser | async-graphql-parser |
|---|---:|---:|---:|
| small | **2.8 µs** [2.7 µs – 2.8 µs] | **12.4 µs** [12.2 µs – 12.7 µs] (4.50×) | **25.3 µs** [23.8 µs – 27.1 µs] (9.17×) |
| readme_demo | **11.4 µs** [11.2 µs – 11.6 µs] | **43.3 µs** [42.7 µs – 44.0 µs] (3.81×) | **96.4 µs** [95.3 µs – 97.5 µs] (8.48×) |
| introspection | **20.3 µs** [19.6 µs – 21.0 µs] | **63.4 µs** [62.3 µs – 64.6 µs] (3.12×) | **138.7 µs** [131.4 µs – 146.0 µs] (6.83×) |
| large_100k | **2.88 ms** [2.83 ms – 2.93 ms] | **7.02 ms** [6.91 ms – 7.13 ms] (2.44×) | **14.30 ms** [13.97 ms – 14.66 ms] (4.97×) |

#### graphql_validate

| Input | ours | apollo-compiler |
|---|---:|---:|
| small | **2.9 µs** [2.8 µs – 2.9 µs] | **10.8 µs** [10.5 µs – 11.1 µs] (3.75×) |
| introspection | **17.4 µs** [16.6 µs – 18.3 µs] | **82.0 µs** [81.1 µs – 83.1 µs] (4.71×) |
| large_100k | **1.85 ms** [1.81 ms – 1.91 ms] | **5.11 ms** [5.04 ms – 5.19 ms] (2.76×) |

#### graphql_parse_and_validate

| Input | ours | apollo-compiler |
|---|---:|---:|
| small | **6.8 µs** [6.7 µs – 6.9 µs] | **54.3 µs** [51.1 µs – 57.8 µs] (8.01×) |
| introspection | **44.9 µs** [43.3 µs – 46.9 µs] | **260.9 µs** [256.8 µs – 265.6 µs] (5.81×) |
| large_100k | **4.07 ms** [3.98 ms – 4.17 ms] | **34.05 ms** [29.88 ms – 38.54 ms] (8.37×) |

### YAML

Inputs: the three shipped configs (`gqlgate.yaml` 9.9 KB,
`example/gqlgate.yaml` 3.7 KB, `deploy/kubernetes/gqlgate.yaml` 2.5 KB) and
`large_200k` (206 KB generated: 174 tables with relationships, four roles
with column lists, filters, block scalars, 174 anchors, aliases and merge
keys). All four are valid for `Config::parse`.

- `ours (node tree)`: the gateway's scanner, parser and tag resolution into
  its node tree (`bench_internals::parse_first_document`), the part that is
  comparable to a DOM. It does not include the typed decode.
- `serde-saphyr`: into a `serde_json::Value` (a serde decode, so it does more
  than the DOMs). `saphyr`: the borrowed `Yaml` DOM. `yaml-rust2`: its DOM.
- `config_parse`: the whole `Config::parse` (env expansion, the node tree,
  the yaml.v3-style typed decode, defaults and validation). It has no
  counterpart: the other crates would need the config structs ported to serde.

#### yaml_parse

| Input | ours (node tree) | serde-saphyr (serde_json::Value) | saphyr (DOM) | yaml-rust2 (DOM) |
|---|---:|---:|---:|---:|
| gqlgate.yaml | **594.0 µs** [585.3 µs – 605.0 µs] | **735.5 µs** [724.1 µs – 746.6 µs] (1.24×) | **351.6 µs** [346.0 µs – 358.4 µs] (0.59×) | **353.7 µs** [341.9 µs – 365.4 µs] (0.60×) |
| example/gqlgate.yaml | **344.6 µs** [314.3 µs – 379.8 µs] | **345.7 µs** [333.3 µs – 360.3 µs] (1.00×) | **168.2 µs** [160.0 µs – 176.3 µs] (0.49×) | **102.2 µs** [100.0 µs – 104.9 µs] (0.30×) |
| deploy/kubernetes/gqlgate.yaml | **221.4 µs** [207.6 µs – 237.8 µs] | **211.2 µs** [205.0 µs – 218.1 µs] (0.95×) | **106.2 µs** [104.9 µs – 107.6 µs] (0.48×) | **105.4 µs** [102.8 µs – 108.5 µs] (0.48×) |
| large_200k | **12.31 ms** [12.04 ms – 12.60 ms] | **27.21 ms** [26.45 ms – 28.04 ms] (2.21×) | **28.26 ms** [26.62 ms – 30.11 ms] (2.29×) | **41.05 ms** [38.97 ms – 43.22 ms] (3.33×) |

#### config_parse

| Input | Config::parse |
|---|---:|
| gqlgate.yaml | **2.01 ms** [1.93 ms – 2.11 ms] |
| example/gqlgate.yaml | **782.3 µs** [726.7 µs – 839.8 µs] |
| deploy/kubernetes/gqlgate.yaml | **639.0 µs** [602.8 µs – 676.5 µs] |
| large_200k | **50.09 ms** [46.73 ms – 54.02 ms] |

### Do the ratios hold? Run 2 against run 3

Competitor time divided by ours (above 1 = ours faster), median against median.

| Group | Input | Competitor | Run 2 | Run 3 |
|---|---|---|---:|---:|
| graphql_parse | small | apollo-parser | 4.50× | 4.59× |
| graphql_parse | small | async-graphql-parser | 9.17× | 9.05× |
| graphql_parse | readme_demo | apollo-parser | 3.81× | 4.12× |
| graphql_parse | readme_demo | async-graphql-parser | 8.48× | 8.18× |
| graphql_parse | introspection | apollo-parser | 3.12× | 2.97× |
| graphql_parse | introspection | async-graphql-parser | 6.83× | 8.50× |
| graphql_parse | large_100k | apollo-parser | 2.44× | 2.77× |
| graphql_parse | large_100k | async-graphql-parser | 4.97× | 5.68× |
| graphql_validate | small | apollo-compiler | 3.75× | 4.31× |
| graphql_validate | introspection | apollo-compiler | 4.71× | 4.64× |
| graphql_validate | large_100k | apollo-compiler | 2.76× | 2.95× |
| graphql_parse_and_validate | small | apollo-compiler | 8.01× | 7.94× |
| graphql_parse_and_validate | introspection | apollo-compiler | 5.81× | 4.78× |
| graphql_parse_and_validate | large_100k | apollo-compiler | 8.37× | 5.56× |
| yaml_parse | gqlgate.yaml | serde-saphyr (serde_json::Value) | 1.24× | 1.16× |
| yaml_parse | gqlgate.yaml | saphyr (DOM) | 0.59× | 0.50× |
| yaml_parse | gqlgate.yaml | yaml-rust2 (DOM) | 0.60× | 0.47× |
| yaml_parse | example/gqlgate.yaml | serde-saphyr (serde_json::Value) | 1.00× | 1.30× |
| yaml_parse | example/gqlgate.yaml | saphyr (DOM) | 0.49× | 0.50× |
| yaml_parse | example/gqlgate.yaml | yaml-rust2 (DOM) | 0.30× | 0.49× |
| yaml_parse | deploy/kubernetes/gqlgate.yaml | serde-saphyr (serde_json::Value) | 0.95× | 1.19× |
| yaml_parse | deploy/kubernetes/gqlgate.yaml | saphyr (DOM) | 0.48× | 0.76× |
| yaml_parse | deploy/kubernetes/gqlgate.yaml | yaml-rust2 (DOM) | 0.48× | 0.56× |
| yaml_parse | large_200k | serde-saphyr (serde_json::Value) | 2.21× | 1.45× |
| yaml_parse | large_200k | saphyr (DOM) | 2.29× | 1.20× |
| yaml_parse | large_200k | yaml-rust2 (DOM) | 3.33× | 0.96× |

GraphQL ratios agree between runs to within about 20% (one exception:
parse-and-validate of the 100 KB document, 8.4× against 5.6×; apollo-compiler's
interval there was wide). The YAML ratios on the small shipped files agree
too. On the 206 KB file they do not: ours against saphyr is 2.3× in one run
and 1.2× in the other, against yaml-rust2 3.3× and 0.96×. Read that row as
"roughly the same speed, possibly faster", not as a measured win.

Within run 2, `Config::parse` of the 206 KB file (50 ms) costs about four
times its node tree (12 ms): the typed decode, not the YAML syntax, dominates.
In run 1 the same comparison came out the other way round, which shows how
much the noise was worth; the run-2 order is the plausible one.
## GraphQL conformance

### graphql-go's validation cases through apollo-compiler

The 324 cases come from `crates/graphql/src/validation/tests/cases.rs`, ported
from graphql-go's `rules_*_test.go`. `build.rs` reads them from there; they
are not copied. They run on the same two schemas on both sides: the rules
harness (Dog/Cat/Human/ComplicatedArgs) and the boxes schema. Those are
written as SDL for apollo-compiler and with the engine's API for ours, and a
check confirms both sides have exactly the same types.

A case states the errors of **one** rule. For the whole-document verdict, a
case counts as:

- *invalid* when it expects errors;
- *valid* when it expects none and the engine's other rules find nothing
  either;
- *valid for its rule, invalid by another* when another rule fires. Mostly
  these are unused fragments and variables in cases written for a different
  rule.

The engine matches the expected verdict on all 324 cases. Its own test suite
also checks the exact messages.

**apollo-compiler agrees on 322 of 324 (99.4%).**

| Expected verdict | Cases | apollo-compiler agrees |
|---|---:|---:|
| invalid | 160 | 160 |
| valid | 59 | 57 |
| valid for its rule, invalid by another | 105 | 105 |

There are two disagreements. In both, graphql-go is lenient and
apollo-compiler follows the spec:

| Rule | Case | graphql-go / ours | apollo-compiler |
|---|---|---|---|
| FieldsOnCorrectType | FieldsOnCorrectType_NilCrash (`mutation` on a schema without a mutation root) | valid | `` `mutation` root operation type is not defined `` |
| OverlappingFieldsCanBeMerged | OverlappingFieldsCanBeMerged_NilCrash (`subscription`, no subscription root) | valid | `` `subscription` root operation type is not defined `` |

graphql-go's validation lets an operation on a missing root type through,
but the spec makes it a validation error.

The verdicts agree; the messages do not. apollo-compiler words, orders and
places its errors its own way, and it reports some as build errors before
validation. None of graphql-go's message texts would survive a switch.

### Spec feature probes

Executable probes run against the harness schema. "n/a" means the document
did not parse, so the engine's validation could not run.

| Feature | Ours: parse | Ours: validate | apollo-parser | apollo-compiler (validate) | async-graphql-parser |
|---|---|---|---|---|---|
| `null` literal in an argument | **rejected** (`Unexpected Name "null"`) | n/a | accepted | valid | accepted |
| `null` as a variable default | **rejected** | n/a | accepted | valid | accepted |
| Block string `"""…"""` | accepted | valid | accepted | valid | accepted |
| Directive on a variable definition `($a: Int @d)` | **rejected** (`Expected $, found @`) | n/a | accepted | rejected: `@deprecated` not allowed there (correct; no built-in directive is) | accepted |
| Braced escape `\u{1F600}` (Oct 2021) | **rejected** | n/a | accepted | valid | **rejected** |
| Surrogate pair `\uD83D\uDE00` | accepted | valid | accepted | valid | **rejected** |
| Lone surrogate `\uD800` (must be rejected since Oct 2021) | **accepted** (as U+FFFD) | valid | rejected | rejected | rejected |
| SDL: `directive @tag repeatable on …` | **rejected** | n/a | accepted | valid schema | accepted |
| SDL: interface implementing an interface | **rejected** | n/a | accepted | valid schema | accepted |
| SDL: schema description | **rejected** | n/a | accepted | valid schema | **rejected** |
| Anonymous operation next to a named one | accepted | invalid (correct) | accepted | invalid (correct) | **rejected at parse time** |
| Field conflict through a fragment nested in a fragment | accepted | **valid** (graphql-go overlooks it) | accepted | invalid (correct) | accepted |
| `mutation` on a schema without a mutation root | accepted | **valid** (graphql-go) | accepted | invalid (correct) | accepted |

Spec deviations of ours. All of them come from graphql-go v0.8.1 and are
kept on purpose:

1. **No `null` literal** (in the spec since June 2018): `f(arg: null)` and
   `$a: Int = null` are syntax errors. Clients send null through variables.
2. **No directives on variable definitions** (spec June 2018 grammar).
3. **No braced Unicode escapes** `\u{1F600}` (spec October 2021).
   Surrogate pairs `\uD83D\uDE00` work.
4. **Lone surrogates are accepted**: `"\uD800"` becomes U+FFFD. Since the
   October 2021 spec they are a syntax error, and apollo-parser and
   async-graphql-parser reject them.
5. **Type system SDL is only skimmed**, because the engine never executes
   it. `repeatable` directives, interfaces implementing interfaces and schema
   descriptions are syntax errors. Clients send executable documents, so this
   matters only if someone posts SDL.
6. **No custom directives in the schema.** The engine knows `@skip`,
   `@include` and `@deprecated` only.
7. **Lenient validation.**
   - An operation on a missing root type passes validation.
   - A field conflict reached through a fragment nested in a fragment is
     overlooked (see the probes).
   - The limits on validation work and nesting depth add a "too complex"
     error that neither graphql-go nor the spec has.

async-graphql-parser has deviations of its own:

- It rejects surrogate-pair escapes and schema descriptions.
- It refuses, at parse time, a document that mixes an anonymous operation
  with others. The spec leaves that to validation, and it is why the README
  demo is benchmarked with named operations.

## YAML conformance

### The official YAML test suite

The suite is github.com/yaml/yaml-test-suite, `data` branch, fetched on
2026-12-28 into the ignored `bench/data/`. It has 402 cases: 308 that should
parse and 94 that should error. "Accepted" means the reader returned a value.

For comparison, a second program (`yamlv3/`, Go 1.27, gopkg.in/yaml.v3
v3.0.1) gives yaml.v3's own verdicts. yaml.v3 is the library the Go gateway
used.

| Reader | Should parse: accepted | Should error: rejected | Total right | Panics |
|---|---:|---:|---:|---:|
| ours, first document (what `Config::parse` reads) | 256 / 308 | 72 / 94 | 328 / 402 (81.6%) | 0 |
| ours, whole stream | 250 / 308 | 79 / 94 | 329 / 402 (81.8%) | 0 |
| yaml.v3 v3.0.1 `Unmarshal` (Go, reference) | 256 / 308 | 72 / 94 | 328 / 402 | 0 |
| yaml.v3 v3.0.1 `Decoder` (Go, reference) | 250 / 308 | 79 / 94 | 329 / 402 | 0 |
| saphyr 0.5 (DOM) | 306 / 308 | 94 / 94 | 400 / 402 (99.5%) | 0 |
| yaml-rust2 0.13 (DOM) | 306 / 308 | 94 / 94 | 400 / 402 (99.5%) | 0 |
| serde-saphyr 3.2 (every document into `IgnoredAny`) | 305 / 308 | 91 / 94 | 396 / 402 (98.5%) | 0 |

Ours is read two ways:

- **First document only.** This is what `Config::parse` does, and what
  yaml.v3's `Unmarshal` does; later documents are never looked at.
- **The whole stream**, as a yaml.v3 `Decoder` would read it.

**Ours gives the same accept/reject verdict as yaml.v3 on all 402 cases, in
both modes.** Every suite failure of ours is a yaml.v3 (libyaml) behaviour,
reproduced on purpose. They fall into these groups:

| Group | Suite cases | What yaml.v3 / ours do |
|---|---|---|
| `%YAML 1.2` / `1.3` directives, reserved directives | 27NA, BEC7, RTP8, W4TN, 2LFX, 6LVF, MUS6/05, MUS6/06, DK95/07; in later documents also 6ZKB, 9DXL (stream only) | Rejected: only `%YAML 1.1` is accepted, and unknown directives are errors. |
| Tabs as separation space | 6BCT, 6CA3, A2M4, DK95/00, DK95/03, DK95/04, Q5MG, 96NN/00, 96NN/01, R4YG, Y79Y/001, Y79Y/010 | Rejected: libyaml treats most tabs as errors. |
| Flow-collection edge cases: `:` on the next line, adjacent values, multi-line implicit keys, empty nodes | 4MUZ/00–02, 5MUD, 5T43, 9SA2, K3WX, NJ66, VJP3/01, UT92, JR7V, 58MP, CFD4, FRK4, HM87/00, WZ62, DBG4 | Rejected: YAML 1.2 relaxations that libyaml never adopted. |
| Empty (null) keys in block mappings, `?` edge cases | 2JQS, 6M2F, NKF9, S3PD, M2N8/00, UKK6/00, SM9W/01, NHX8 | Rejected. |
| Anchor names with `:` or non-ASCII | 2SXE, 8XYN, W5VH | Rejected: libyaml allows `[A-Za-z0-9_-]` only. |
| `\/` escape | 3UYS | Rejected (a YAML 1.2 addition). |
| Document-end markers without content | HWV9, QT73 | Rejected. |
| Documents after the first: bare documents after `...`, zero-indented block scalars | 7Z25, DK3J, FP8R, M7A3 (stream only) | The first document reads fine. Reading past it fails (`did not find expected <document start>`, `could not find expected directive name`). |
| Should error, accepted in both modes: no space before `#`, `-` in flow, over- or under-indented lines, `\'` escape, comma in a tag, directive without a preceding `...` | SU5Z, X4QW, 9JBA, CVW2, G5U8, YJV2, 9C9N, QB6E, DK95/01, S98Z, Y79Y/003, HRE5, U99R, 9HCY, MUS6/00 | Accepted: libyaml is lenient here. |
| Should error, accepted only by the first-document read | 3HFZ, 4H7K, BS4K, EB22, KS4U, QLJ7, RHX7 | The error is after the first document, which `Unmarshal` never reads. |

None of the shipped configs comes near these cases. What a config author can
notice is exactly what they saw with the Go gateway:

- tabs are errors;
- `%YAML 1.2` is refused;
- `yes`/`no`/`on`/`off` are booleans for boolean fields (YAML 1.1).

saphyr and yaml-rust2 fail only 2JQS and X38W. Both times they reject
duplicate keys that the suite treats as distinct nodes: two null keys in one
case, two aliased collections in the other. serde-saphyr also fails 565N, a
`!!binary` scalar it will not put into a string unless an option allows it.
It accepts three bad inputs (9C9N, DK95/01, QB6E), all indentation
leniency.

## Verdict

### GraphQL: ours is faster; apollo-compiler is more correct

- **Speed: ours wins every comparison, and the ratios held across runs.**
  Parsing is 2.4–4.5× faster than apollo-parser and 5–9× faster than
  async-graphql-parser. Validation alone is 2.8–4.7× faster than
  apollo-compiler, and parse plus validate is 5.8–8.4× faster. Part of the
  gap is work ours does not do: apollo-parser builds a lossless syntax tree,
  and apollo-compiler then builds an AST, a schema-aware document and source
  maps for its diagnostics. At these sizes (microseconds for real queries)
  neither engine would be the bottleneck of a request that goes to TiDB.
- **Correctness: apollo-compiler.** It follows the current spec: `null`
  literals, directives on variables, braced Unicode escapes, a rejected lone
  surrogate, full SDL, and the two validation cases graphql-go lets through.
  On graphql-go's own 324 cases it reaches the same valid/invalid verdict 322
  times. Both misses are cases where graphql-go is the one that is wrong.
  async-graphql-parser is the slowest and also deviates: it rejects surrogate
  pairs, and it refuses documents at parse time that the spec leaves to
  validation.
- **What switching would break for clients of the Go gateway:**
  1. **Every error message.** Today's messages, locations and order are
     graphql-go's, byte for byte, and the engine's tests assert them. Clients
     or tests that match on message text, such as
     `Cannot query field "x" on type "Y". Did you mean ...`, would see
     apollo-compiler's wording instead, and syntax errors would lose the
     `Syntax Error GraphQL request (l:c)` form.
  2. **Some accepted queries become invalid:** a field conflict reached
     through a fragment nested in a fragment; an operation on a root type the
     schema lacks; a string with a lone `\uD800` escape. Each one is a client
     bug that graphql-go tolerated.
  3. **The rest is additive.** `null` literals, variable directives and
     `\u{…}` would start to work, which breaks no one.
  4. **The integration costs.** apollo-compiler validates against its own
     `Schema`, while the gateway builds its schema in code, with resolvers,
     and executes its own AST. A switch means generating SDL (or an apollo
     `Schema`) per role schema and keeping it identical. It also means
     parsing twice or converting between the two ASTs. That would give back
     much of the speed and add a new place for the two to disagree.

  **Recommendation: keep the engine.** To close the spec gaps, the cheap ones
  are the `null` literal and rejecting lone surrogates in the lexer. Both are
  deliberate deviations from graphql-go, so each needs a decision about Go
  parity first.

### YAML: the standard crates are more correct and faster on real configs; ours is exactly yaml.v3

- **Speed: mixed, and partly a loss.** On the three shipped configs, saphyr
  and yaml-rust2 build their DOM in about half the time of our node tree.
  That result held in both runs. serde-saphyr into a `serde_json::Value` is
  as fast as ours or up to 1.3× slower. On the 206 KB generated config, ours
  was 1.2–2.3× faster than saphyr and 1.45–2.2× faster than serde-saphyr.
  Against yaml-rust2 it measured 0.96× in one run and 3.3× in the other, so
  no clear result. In absolute terms all of this is irrelevant: the
  gateway's real config parses, fully decoded and validated, in about 2 ms,
  once at startup and on each hot reload.
- **Correctness against the YAML spec: saphyr and yaml-rust2, clearly:**
  400 of 402 suite cases, against 328 for ours. serde-saphyr gets 396.
- **Correctness against what the gateway promises (Go parity): ours,
  exactly.** On the 402 suite inputs, ours accepts and rejects exactly what
  yaml.v3 v3.0.1 does, case for case, in both the first-document and the
  whole-stream readings. Every spec failure is a yaml.v3 behaviour,
  reproduced on purpose.
- **What switching would break for configs migrating from the Go gateway:**
  1. **Every error message.** yaml.v3's `yaml: line N: …` syntax errors are
     replaced. So is its single `yaml: unmarshal errors:` message, which
     lists every type error and unknown field in one go. serde reports the
     first error only, and `crates/config/src/parity_tests.rs` asserts the
     Go wording.
  2. **YAML 1.1 typing.** serde-saphyr accepts `yes`/`no`/`on`/`off` for
     bool fields by default (`strict_booleans: false`) and supports merge
     keys. The saphyr and yaml-rust2 DOMs give `yes` as a string and `<<` as
     a plain key, so a decoder on top of them would have to re-implement
     both. The rest of yaml.v3's tag resolution (`resolve.rs`) would need
     checking rule by rule against the parity tests. This was not measured
     here.
  3. **Acceptance moves in both directions, at the edges only.** A switch
     would start accepting tabs as separators, `%YAML 1.2` and the flow-style
     relaxations. It would reject the 15 malformed inputs yaml.v3 tolerates
     (for example `key: "a"#comment`) and, in saphyr's case, two documents
     with duplicate null or alias keys. None of the shipped configs touch
     these, but a hand-written config that relied on yaml.v3's leniency
     would stop loading.

  **Recommendation: keep the reader.** It costs well under a millisecond per
  config and gives Go-identical behaviour. A switch would buy spec
  conformance that configs do not need and lose the error messages that make
  the migration seamless. If the reader ever has to accept YAML 1.2 input,
  serde-saphyr is the candidate: it has YAML 1.1 boolean and merge-key
  support, and it rejects 91 of the 94 bad inputs.
