# Language reference

afkd is a hybrid scripting language of declarations and procs. This reference specifies it construct by construct: its grammar, meaning and load errors.

The reference is normative: it describes the language exactly as afkd builds and checks it today. The [language overview](overview.md) tours the same language by example. The [design record](../lang-v2.md) is the specification the language was built from, and it keeps the history, alternatives and decisions that this page leaves out.

## Notation

**Grammar** is written in `text` blocks:

- `'x'` is a literal token, and a bare word names a rule.
- `[ a ]` is optional, `{ a }` repeats zero or more times, `a | b` is a choice, and `( … )` groups.
- Each block lists only the rules its section is about. The rules it uses from elsewhere are defined once: the literals in §1.7 and §1.8, `type` and `qualified_name` in §2.1, `expr` in §3.1, and `block` in §4.1.

**Errors** are the diagnostics a construct can produce:

- An **error** is a load error. `afkd validate` reports it, and the daemon refuses to load the config. Every error names the file, line and column, underlines the code at fault, and most carry a `hint:` line that writes the fix.
- A **warning** is reported too, but it never stops a load and never changes `afkd validate`'s exit code.
- **Fails the run** means a fault at run time: the run stops, and the run's log names the reason.

A message is quoted as afkd prints it. Angle brackets stand for the name, type or value it names: `` cannot apply + to <type> and <type> ``. Each section lists the errors its construct produces. An error that several constructs share is listed once, where it belongs, and the other sections point there.

**Examples.** Every ` ```afkd ` block on this page loads, so a reader can copy and edit any of them. A block of statements loads as the body of a service's `on_run` slot, and a block of declarations as a file of its own; both get the std imports, and the agents, sandboxes, queues and services they name, from the file around them. Code that does not load, such as an error case, is a `text` block with afkd's diagnostic under it:

```text
daemon.afkd:2:6: error: a condition is a bool, found int
  if retries { }
     ^^^^^^^
  hint: compare it: retries > 0
```

**Section numbers** such as §2.6 refer to this page. A chapter of the parts not yet written is named by its number.

## Contents

**Part 1: the core language**

1. [Lexical structure](#1-lexical-structure): [source files](#11-source-files), [comments](#12-comments), [statements and separators](#13-statements-and-separators), [identifiers](#14-identifiers), [naming conventions](#15-naming-conventions), [reserved words](#16-reserved-words), [literals](#17-literals), [strings](#18-strings)
2. [Types](#2-types): [the types](#21-the-types), [primitive types](#22-primitive-types), [lists and maps](#23-lists-and-maps), [enums](#24-enums), [structs](#25-structs), [optional types and nil](#26-optional-types-and-nil), [proc types](#27-proc-types), [core and agent types](#28-core-and-agent-types), [error types](#29-error-types), [plugin handle types](#210-plugin-handle-types), [inference and annotation](#211-inference-and-annotation), [value semantics](#212-value-semantics)
3. [Expressions](#3-expressions): [precedence](#31-precedence), [arithmetic and joining](#32-arithmetic-and-joining), [comparison](#33-comparison), [conditions and logical operators](#34-conditions-and-logical-operators), [fallback](#35-fallback), [field access and indexing](#36-field-access-and-indexing), [calls](#37-calls)
4. [Statements](#4-statements): [blocks](#41-blocks), [expression statements](#42-expression-statements), [locals](#43-locals), [assignment](#44-assignment), [`if`](#45-if), [`for`](#46-for), [`break`](#47-break), [`return`](#48-return), [`fail`](#49-fail), [shell lines](#410-shell-lines), [`parallel`](#411-parallel), [`with`](#412-with), [failure rules](#413-failure-rules)

**Part 2: declarations and definitions** (not yet written; until then, the design record holds the rules)

5. Declarations and constants: [design record §4](../lang-v2.md#4-declarations)
6. Procs: [design record §8](../lang-v2.md#8-procs)
7. Agents and replies: [design record §9](../lang-v2.md#9-agents)
8. Sandboxes: [design record §10](../lang-v2.md#10-sandboxes)
9. Queues: [design record §11](../lang-v2.md#11-queues)
10. Services: [design record §12](../lang-v2.md#12-services)
11. Triggers: [design record §13](../lang-v2.md#13-triggers)

**Part 3: programs and the runtime** (not yet written; until then, the design record holds the rules)

12. Packages and imports: [design record §3](../lang-v2.md#3-program-structure)
13. Plugins: [design record §16](../lang-v2.md#16-plugins)
14. Standard library: [design record §14](../lang-v2.md#14-standard-library)
15. Load-time validation: [design record §18](../lang-v2.md#18-load-time-validation)
16. Runtime: [design record §19](../lang-v2.md#19-runtime-semantics)

## 1. Lexical structure

### 1.1 Source files

A config is a tree of `.afkd` files rooted at one entry file, `daemon.afkd`. How the files of a tree join into packages is chapter 12.

- A file is UTF-8 text with the extension `.afkd`.
- A file is at most 4 MiB.
- Brackets, blocks, bodies, operator chains and `#{…}` interpolations nest at most 256 deep. A constant's value nests at most 256 deep too, and its other limits are chapter 5's.
- No file names its package: the directory it sits in does. A `package` line is an error wherever it stands, and the rest of the file is read as if the line were gone.
- A `#!` line is allowed as the very first line of a file, and is ignored, so `#!/usr/bin/env afkd` works.
- A plugin's config file and the client file `top.afkd` are written in the same language, but hold settings only: no imports and no declarations (design record [§16.4](../lang-v2.md#164-plugin-config-files) and [§17.2](../lang-v2.md#172-client-file-topafkd)).

```afkd
#!/usr/bin/env afkd
// ~/.config/afkd/daemon.afkd: the entry file of package main.
import "core"
import "core:manual"

greet :: service(manual) {
  on_run(run: core.Run) {
    $ echo こんにちは from #{run.id}
  }
}
```

**Errors**

- `the file is not UTF-8 text`.
- `file larger than 4 MiB`. Hint: `split it into several files in the same directory`.
- `nesting deeper than 256`, once per file, at the opener that crosses the bound. Hint: `brackets, blocks, bodies, operator chains and interpolations nest at most 256 deep`.
- `a file's package is its directory; delete this line`, at a `package` line. Its hint quotes what the file goes on with:

  ```text
  daemon.afkd:1:1: error: a file's package is its directory; delete this line
  package main // the entry
  ^^^^^^^^^^^^
    hint: without it, the file goes on with `import "shared"` (daemon.afkd:2)
  ```

- `` `#!` is only allowed as the first line of a file ``, at a `#!` past line 1. Hint: ``delete it; only line 1 may start with `#!` ``.

### 1.2 Comments

```text
line_comment  = '//' { any character but a line break }
block_comment = '/*' { block_comment | any character } '*/'
```

- `//` starts a comment that runs to the end of the line.
- `/* … */` is a block comment. Block comments nest, so commenting out code that already holds one works.
- Neither is a comment inside a string, or on the part of a `$` line that belongs to the shell (§4.10). There, `//` and `/*` are the text the shell gets.
- `#` does not start a comment. It appears only in `#{…}` interpolation (§1.8), in a first-line `#!` (§1.1), and as shell text on a `$` line.

```afkd
// The nightly build. A line comment runs to the end of the line.
import "core"
import "core:daily"

/* A block comment spans lines,
   /* nests, */
   and ends here. */

BUILD :: 42
TAG   :: "build #{BUILD} — ビルド" // `#` opens interpolation and nothing else

nightly :: service(daily) {
  at "02:30"

  on_run(run: core.Run) {
    $ echo #{TAG} # the shell's comment // still the shell's text
  }
}
```

**Errors**

- `unterminated block comment`, at a `/*` that no `*/` closes. Hint: ``close it with `*/`; block comments nest, so every `/*` needs one``.
- `` `#` does not start a comment ``. Hint: ``use `//` ``.

### 1.3 Statements and separators

- A statement, a setting or a declaration ends at a line break, at `;`, or at the `}` that closes its block.
- Two statements, two settings or two declarations on one line are separated by `;`.
- Inside `( )`, `[ ]` and a map literal's `{ }`, line breaks are not significant. An expression that has to span lines is wrapped in parentheses.
- A setting whose list value ends in `,` continues on the next line. Blank lines and comment lines in between are skipped, and the next item either ends the value or carries it on with another `,`.
- `\` continues a line only on a `$` line, where it belongs to the shell (§4.10).

`agent(claude) { model "opus"; effort high }` is two settings, and without the `;` it is an error. `afkd fmt` puts `;`-separated items on lines of their own, so the examples on this page never show one.

```afkd
import "core"
import "core:fswatch"

CHECKS :: [ "cargo fmt --check", "cargo clippy -- -D warnings" ]

docs :: service(fswatch) {
  paths "docs/",
        // the Japanese notes are watched too
        "README.md",
        "日本語/メモ.md"

  on_run(run: core.Run, changes: list[string]) {
    if len(changes) > 20 { fail("too many changes at once: #{len(changes)}") }
    for check in CHECKS {
      r := sh(check, timeout=20m)
      if !r.ok { fail("#{check}: #{r.error}") }
    }
  }
}
```

**Errors**

- `` missing `;` between two settings on one line ``, and the same for `two statements` and `two declarations`. Hint: ``separate them with `;`, or put each on its own line``.
- `` the list after `<key>` ends in `,`, but no item follows ``, at the `,`. Hint: ``a trailing `,` carries the list onto the next line: remove it, or write the next item there``.
- `` `\` continues a line only on a `$` line ``. Hint: `wrap an expression that spans lines in parentheses`.
- `` unclosed `{` ``, and the same for `(` and `[`, at the opener. Hint: ``close it with `}` ``.
- `` unmatched `}` ``, and the same for `)` and `]`. Hint: ``nothing before it opens it: delete it, or add the `{` it closes``.

### 1.4 Identifiers

```text
identifier = ( letter | '_' ) { letter | digit | '_' }
letter     = 'A' … 'Z' | 'a' … 'z'
digit      = '0' … '9'
```

- An identifier is ASCII letters, digits and `_`, and does not start with a digit. A letter outside ASCII is an error, in a name and in a `#{…}` alike. Strings and comments hold any text.
- Identifiers are case-sensitive: a name is used exactly as it was declared.
- Two names in one scope that differ only in case, such as `REPO` and `repo`, are an error, reported at one of them with a note at the other.
- A bare word is always a name, never a string. Every name is looked up at load, and an unknown one is an error.
- `_` alone is the discard. It stands as a `for` binding (§4.6), as a slot's parameter, as a name in a destructuring `:=` or `=` (§4.3, §4.4), and as the target of `_ = expr`. It is never read and never declared.

<!-- validate: steps -->
```afkd
owners := { blog: "ada", "web-ui": "グレース" }
for name, _ in owners {
  $ echo #{name}
}
notes, _ := fs.read_file("notes/今日.md")
_ = $ ./notify.sh #{notes}
```

**Errors**

- `` invalid identifier `<text>` ``. Hint: ``an identifier is ASCII letters, digits and `_` ``.
- `"<name>" and "<name>" differ only in case`, with a note at the earlier one. Hint: `names are case-sensitive but must not differ only in case; rename one`.
- `unknown name "<name>"`. Its hint names the nearest visible name and where it is declared, as in `did you mean "verdict" (daemon.afkd:5)?`. A name that an installed plugin the file does not import would bind gets `did you mean "inbox"? add import "@local/inbox"`.
- `"_" cannot be read`. Hint: `give the value a name to read it`.
- `"_" discards a value and declares nothing`, at `_ := …` or `_ :: …`. Hint: ``drop the value with `_ = …`, or give it a name``.
- `a destructuring of only _ keeps nothing`. Hint: ``drop every value with `_ = …` ``.

### 1.5 Naming conventions

Every declared name is written in the case its kind takes:

| Case | Example | Applies to |
| --- | --- | --- |
| `Ada_Case` | `Repo`, `Http_Request` | types: structs, enums and schemas, and a plugin's handle types, which `afkd install` refuses otherwise |
| `UPPER_SNAKE` | `REPO`, `GIT_WRITES` | constants: every `name :: value`, top-level or in a block, that is not a definition, proc, struct, enum, schema or instance |
| `lower_snake` | `run_tests`, `repo_jail` | everything else declared: procs, agents, sandboxes, queues, services, schema instances, parameters, locals, loop variables, struct and schema fields, enum members, package directories and `as` names |

- A name is split into words at each `_` and wherever its case changes: `myRepo` is `my` `Repo`, `HTTPRequest` is `HTTP` `Request`, and `SHA256SUM` and `v2` are one word each.
- `lower_snake` writes every word in lower case, `UPPER_SNAKE` every word in upper case, and `Ada_Case` capitalises each word. The words are joined by one `_`, so a leading, trailing or doubled `_` is out of case.
- A name out of case is an error whose hint writes it in case: `myRepo` to `my_repo`, `MyStruct` to `My_Struct`, `sites` to `SITES`, a struct `repo_info` to `Repo_Info`.
- Map keys are data and are not checked, and neither are afkd's and plugins' own words: enum words, kind names, and the names a plugin gives its actions and fields.

```afkd
Method :: enum { get, post }

Http_Request :: struct {
  url: string,
  method: Method,
}

API_BASE :: "https://api.example.com/v2"
PORTS    :: { Blog: 8789, "web-ui": 8788 }

send_request :: proc(request: Http_Request, retry_count: int) -> bool {
  has_url := request.url != ""
  return has_url && retry_count > 0
}
```

**Errors**

- `<kind> "<name>" is not <case>`, where `<kind>` is what the name declares: `constant "sites" is not UPPER_SNAKE`, `struct "HTTPRequest" is not Ada_Case`, `parameter "phaseName" is not lower_snake`, `enum member "POST" is not lower_snake`. Hint: `rename it to "<name in case>"`.
- For a name that no case can spell, such as `_1`, the hint is `start it with a letter`.
- `directory "<path>/" cannot be a package: "<dir>" is not a lower_snake name`, where `<dir>` is the path's last directory, as in `directory "clients/Acme-Corp/" cannot be a package: "Acme-Corp" is not a lower_snake name`. Hint: `rename the directory to "<name in case>"`, or `rename the directory to a lower_snake name` where no such name can be made, as for `05-jobs`.

### 1.6 Reserved words

| Group | Words |
| --- | --- |
| Keywords | `package` `import` `proc` `if` `else` `for` `in` `return` `break` `with` `parallel` `struct` `enum` `schema` `true` `false` `nil` `self` |
| Definition kinds | `agent` `sandbox` `queue` `service` |
| Prelude | `sh` `len` `delete_key` `has_key` `contains` `int` `float` `fail` |

`sandbox` is both a definition kind and the prelude's withable `sandbox(…)` (§4.12).

- No reserved word may be declared: not as a constant, definition, proc, parameter, local, loop variable or field, not as an `import … as` name, and not as a package directory's name.
- Nothing else is reserved. The std packages, `core`, `fs`, `git`, `env`, `daemon`, `time`, `strconv` and the trigger kinds, are bound only in a file that imports them, and are free names anywhere else. `daemon { … }` is the daemon's settings block wherever it stands, read by the word and the brace after it.

**Errors**

- `"<word>" is a reserved word and cannot be a name`. Hint: `pick another name`.
- Where the grammar wants a name and finds a keyword, the error is the parser's, as in `` expected a parameter name, found `if` ``. Hint: `` `if` is a reserved word; pick another name ``.
- `directory "<path>/" cannot be a package: "<dir>" is a reserved word`. Hint: `rename the directory`.

**Words from other languages.** A few spellings that other languages use are not words of this one. Each is one error whose hint writes the form this language uses:

- `let x = v`, `var x = v` and `const X = v`: `` `let` is not a keyword `` (or `var`, `const`). At the top level the hint is ``a constant is declared with `::`: write `X :: v` ``; in a block it is ``a local is declared with `:=`: write `x := v` ``.
- `fn`, `def`, `function` and `func` before a name: `` `fn` is not a keyword ``. Hint: ``a proc is declared with `::`: write `deploy :: proc(…) { … }` ``, the name in `lower_snake`.
- `while`: `` `while` is not a keyword ``. Hint: ``loops are bounded: write `for _ in 0..<n { … }` ``.
- `elif` and `elsif`: `` `elif` is not a keyword ``. Hint: ``write `} else if … {` on the closing brace's line``.
- `null`, `None` and `undefined`: `unknown name "null"`. Hint: `afkd spells "no value" nil, and only a T? holds it`.
- `True`, `False`, `yes`, `no`, `on` and `off`: `unknown name "True"`. Hint: `did you mean "true"?`, or `"false"`.
- A top-level `x := 1` or `X = 1`: `` expected `::` after `x`, found `:=` ``. Hint: ``a top-level name is declared with `::`: x :: …``, with the name.
- `x = 1` in a block where no `x` is declared: `"x" is not declared`. Hint: ``declare it with `:=`: write `x := 1` ``.

Each of these is read as the habit only right before a name or a value, so `while`, `let` and `elif` still work as names.

### 1.7 Literals

```text
int_lit       = digit { [ '_' ] digit }
float_lit     = int_lit '.' int_lit
duration_lit  = duration_part { duration_part }
duration_part = int_lit unit
unit          = 'd' | 'h' | 'm' | 's' | 'ms'
jitter_range  = duration_lit '~' duration_lit
bool_lit      = 'true' | 'false'
nil_lit       = 'nil'
enum_lit      = '.' identifier
list_lit      = '[' [ expr { ',' expr } [ ',' ] ] ']'
map_lit       = '{' [ entry { ',' entry } [ ',' ] ] '}'
entry         = ( identifier | string_lit ) ':' expr
```

**Integers** are decimal digits, with `_` allowed between two digits: `3`, `1_000`. An integer is 64-bit, so the largest is `9223372036854775807`. A negative value is unary `-` before a literal (§3.2); the least integer, `-9223372036854775807 - 1`, has no literal of its own. There is no hex.

**Floats** are digits, a `.` and digits: `0.5`, `3.0`, `1_250.50`. `_` goes between two digits on either side of the point. A digit is required on both sides, so `.5` and `1.` are errors. There is no exponent form. A float is a 64-bit IEEE double that is never NaN or infinite (§3.2).

**Durations** are one or more parts, each a whole number and a unit, with nothing between them:

- The units are `d` (24 hours), `h`, `m`, `s` and `ms`. They are written largest first, each at most once: `500ms`, `4h`, `7d`, `1h30m`, `2d12h`, `1s500ms`.
- A part may exceed the next unit up, as in `90m` or `1h90m`. A duration is its parts added up, so `1h30m == 90m` and `7d == 168h`, and `afkd fmt` leaves a literal as written.
- A duration is a whole number of milliseconds in 64 bits, so the longest literal is `106751991167d7h12m55s807ms`.
- A duration's numbers are whole: `1.5s` is an error, written `1500ms` or `1s500ms`.

**Jitter ranges** are two durations joined by `~`, low first: `1m~3m`. A range is only ever the value of a setting whose schema takes one, such as an `interval` service's `every` (chapter 11), and each read of the setting picks a duration uniformly in the range. Spaces around the `~` are allowed, and `afkd fmt` drops them.

**Booleans** are `true` and `false`.

**`nil`** is the value of a `T?` that holds nothing (§2.6). It is written only where a `T?` is expected: an argument, a return value, a struct field, an `=` to a `T?` place, an item of a list of `T?`, a parameter's default, and either side of `==` or `!=`.

**Enum values** are a `.` directly followed by a member's name, `.staging`, where an expression starts. The value belongs to the enum its context expects (§2.4).

**Lists** are `[ a, b, c ]`, items separated by commas. A list on one line has no trailing comma; a list over several lines ends every item, the last one included, with a comma. `[ ]` is the empty list. A setting writes a list without its brackets, `paths "docs/", "README.md"` (chapter 5); code and constants always write them.

**Maps** are `{ key: value, … }`, with the comma rules of lists. A key is literal: a bare identifier key is the string of its spelling and is never looked up, and a key that is not an identifier is quoted, `{ "web-ui": 8788 }`. `afkd fmt` writes an identifier key bare. `{ }` is the empty map. Lists and maps are typed in §2.3.

```afkd
RETRIES :: 3
BIG     :: 1_000_000
PARK_AT :: 0.92
BUDGET  :: 1_250.50
POLL    :: 1h30m
WEEK    :: 7d
SLOW    :: 1s500ms
VERBOSE :: false
CHECKS  :: [ "cargo fmt --check", "cargo clippy -- -D warnings" ]
SITES   :: { blog: "/srv/blog", "web-ui": "/srv/web ui", "日本": "/srv/日本 ✓" }
```

A jitter range in its one place, a setting's value:

```afkd
import "core"
import "core:interval"

poll :: service(interval) {
  every 4m30s~7m

  on_run(run: core.Run) {
    $ ./sync-inbox.sh
  }
}
```

**Errors**

- `` invalid number `<text>` ``, for a number that does not read. Its hint says why: ``` `_` goes between two digits, as in `1_000` ```, `write 1.0` or `write 0.5` for a missing digit, ``a float is digits, `.` and digits, as in `1.5`; there is no exponent``, `numbers are decimal; there is no hex`, `the largest integer is 9223372036854775807`, `the float is too large`, and ``a duration's numbers are whole, as in `1500ms` or `1s500ms` `` for `1.5s`.
- `` invalid duration `<text>` ``, for a duration that does not read. Its hint writes the duration in order, each unit once with its numbers summed: ``a duration's units go from largest to smallest, each once: write `1h30m` `` for `30m1h`, `` write `3h` `` for `1h2h`, ``a duration has no spaces inside: write `1h30m` `` for `1h 30m`. The other hints are ``unknown unit `min`; a duration's units are `d`, `h`, `m`, `s` and `ms` ``, ``each part of a duration is a number and a unit, as in `1h30m` `` and `the duration is too large`.
- `a jitter range runs from low to high`, for `3m~2m`. Hint: `write 2m~3m`.
- `a jitter range needs two different durations`, for `2m~2m`. Hint: `write one duration for a fixed value`.
- `a jitter range is written lo~hi, not lo to hi`. Hint: `write 2m~3m`.
- `` `..` is not an operator ``. Hint: ``a jitter range is `2m~3m`; `..<` is the loop range``.
- `` unexpected `~` ``, for a range anywhere but a setting's value. Hint: ``` `~` makes a jitter range only as a setting's value, `poll_interval 1m~3m`, or marks a named-only parameter: `proc(~at: int)` ```.
- `nil has no type of its own`, for `x := nil`. Its hint says to start the local from a `T?` (§2.6).
- `nil has no type here`, for a `nil` where no `T?` is expected. Hint: `nil is a value only where a T? is expected: an argument, a return, a field or an = to a T? place`.
- `` missing `,` between list items ``, and `map entries`. Hint: ``separate list items with `,` ``.
- `` trailing `,` in a one-line list ``, and `map`. Hint: ``drop it; only a list spanning lines ends in `,` ``.
- `` missing trailing `,` in a multi-line list ``, and `map`. Hint: ``a list spanning lines ends every item with `,`, the last one included``.
- `a map key cannot interpolate`. Hint: ``keys are literal; set a computed key with `m[key] = value` ``.
- `` expected a map key, found `<token>` ``, for a key that is neither an identifier nor a string.

### 1.8 Strings

```text
string_lit    = '"' { character | escape | interpolation } '"'
escape        = '\"' | '\\' | '\n' | '\t'
interpolation = '#{' expr '}'
backtick_lit  = fence line_break { line } closing_fence
fence         = '`' { '`' }
```

**`"…"` strings** stay on one line. The escapes are `\"`, `\\`, `\n` and `\t`, and any other backslash is an error.

**Backtick strings** hold text over several lines:

- A run of N backticks opens the string and ends its line. The string ends at the next line whose only content is a run of exactly N backticks, its closing fence. Any other run of backticks is content, so text with single backticks takes a double fence, and a markdown code fence in the text is content too.
- The line break after the opener and the one before the closer are not part of the text.
- The closing fence's indentation is stripped from every line. A line that holds text and is indented less than the closing fence is an error.
- There are no escapes. `#{…}` interpolates, and `##{` is a literal `#{`.
- A backtick string is multi-line only. `"…"` is the one-line form, and a backtick string that opens and closes on one line is an error.

**Interpolation.** `#{expr}` in either kind of string inserts the value of one expression of type `string`, `int`, `float`, `duration`, `bool` or an enum:

- A string is inserted as it is, an int in decimal, a bool as `true` or `false`, and an enum value as its member's name.
- A float is the shortest decimal that reads back as the same value. It is never written with an exponent, and always with a `.`: `2.0`, `0.92`, `1250.5`.
- A duration is written in at most its two largest units, the second left out when it is zero. It is rounded half up to the smaller unit it shows, and a value that rounds up into the next unit is written in that one, so 59.5 seconds is `1m`. A measured time, such as a result's `duration`, is first rounded half up to the millisecond. A negative duration is its size after a `-`, as in `-1m30s`, and zero is `0ms`. The text reads back as a duration literal of the rounded value.
- A string that is nothing but one `#{x}` is how an int, float, duration, bool or enum value becomes a string.
- `##{` is a literal `#{`, and `$NAME` is never touched: it reaches the shell or the agent as written.
- The text is inserted as it is in every string, including the one `sh(…)` runs. Only on a `$` line is it shell-quoted (§4.10).

| Duration | `#{d}` writes |
| --- | --- |
| 1 day 14 hours 22 minutes | `1d14h` |
| 2 days 0 hours 5 minutes | `2d` |
| 3 hours 5 minutes 40 seconds | `3h6m` |
| 1 hour 59 minutes 31 seconds | `2h` |
| 1 minute 30.9 seconds | `1m31s` |
| 59.6 seconds | `1m` |
| 30.4 seconds | `30s` |
| 150 milliseconds | `150ms` |
| zero | `0ms` |

<!-- validate: steps -->
```afkd
title := "Ship the café menu — メニュー ✓"
quote := "she said \"ship it\"\n\tand left"
ratio := 0.75
took := 1h + 59m + 31s
prompt := ``
  Implement "#{title}", try #{1 + 1} of 3.
  Start your answer with `## Plan`, and write ##{name} as it is.
  Leave $AFKD_SCRATCH_DIR to the shell.
  ``
$ printf '%s\n' #{prompt} #{quote}
$ echo #{ratio} #{took}
```

The last line prints `0.75 2h`.

**Errors**

- `` unknown escape `<escape>` ``. Hint: ``the escapes are `\"`, `\\`, `\n` and `\t` ``.
- `unterminated string`. Hint: `a "..." string ends on its own line; use a backtick string for multi-line text`.
- `` unexpected character `'` ``, for a string in single quotes. Hint: `strings are written in double quotes: "<text>"`.
- `a backtick string cannot open and close on one line`. Hint: `use "..." for one line of text`.
- `an opening fence must end its line`. Hint: `start the text on the next line`.
- `unterminated backtick string`. Hint: `close it with a line holding exactly <N> backticks`.
- `line indented less than its closing fence`, with a note at the closing fence. Hint: `indent it at least as far as the closing fence`.
- `empty interpolation`. Hint: ``put the value to insert between the braces: `#{name}` ``.
- `` unexpected `<token>` in interpolation ``. Hint: `an interpolation holds one expression`.
- `unterminated interpolation`. Hint: ``close it with `}` on the same line; `##{` writes a literal `#{` ``.
- `` a backtick string cannot appear inside `#{...}` ``. Hint: `bind the text to a local first, then interpolate the local`.
- `cannot interpolate a <type>`. For a list, a map or a `core.Process_Result` the hint is `#{…} takes a string, int, duration or bool`. For a struct, a handle or an error it is `interpolate one of its fields: #{<name>.<field>}`, for a `T?` it is `<name> may be nil: #{<name> ?? "…"}, or check it first: if <name> != nil { … }`, and for a proc value it is `a proc value is code, not text: interpolate a name kept beside it`.

## 2. Types

The language is statically typed: every expression's type is known at load, before anything runs. Constants and locals infer their types, and parameters and return types are written (§2.11).

### 2.1 The types

| Type | Values | Written | Section |
| --- | --- | --- | --- |
| `int` | 64-bit whole numbers | `3`, `-1`, `1_000` | §2.2 |
| `float` | 64-bit doubles, never NaN or infinite | `0.92`, `-1.5`, `1_250.50` | §2.2 |
| `bool` | truth values | `true`, `false` | §2.2 |
| `string` | text | `"…"`, a backtick string | §2.2 |
| `duration` | lengths of time | `500ms`, `1h30m`, `7d` | §2.2 |
| `list[T]` | ordered items of one type | `[ "blog", "docs" ]` | §2.3 |
| `map[T]` | string keys to values of one type | `{ blog: "/srv/blog" }` | §2.3 |
| enum types | a member of a declared set | `Target.staging`, `.staging` | §2.4 |
| struct types | declared records | `Repo{ path: "/srv/afkd" }` | §2.5 |
| `T?` | a `T` or `nil` | `string?`, `nil` | §2.6 |
| proc types | a proc of the signature | `proc(dir: string) -> bool` | §2.7 |
| `core` types | the runtime's values | `core.Run`, `core.Process_Result` | §2.8 |
| agent types | an agent of one kind, and its reply | `claude.Agent`, `claude.Reply` | §2.8 |
| error types | why a call failed | `fs.Error`, `kanban.Error` | §2.9 |
| handle types | items a plugin hands over | `kanban.Card` | §2.10 |
| schema types | settings types a config declares | `Target`, and its instances | chapter 5 |

```text
type           = base [ '?' ]
base           = 'int' | 'float' | 'bool' | 'string' | 'duration'
               | 'list' '[' type ']' | 'map' '[' type ']'
               | qualified_name
               | proc_type                          (§2.7)
               | '(' type ')'
qualified_name = identifier [ '.' identifier ]
```

- Only the primitives, `list` and `map` are global. Every other type lives in a namespace: the runtime's in `core`, an agent kind's in its `vendor` package (`claude.Reply`), a std package's error in that package (`fs.Error`), a plugin's under its leaf (`kanban.Card`), and a config's own structs, enums and schemas in the package that declares them, read from another package as `shared.Repo`.
- A std or vendor type is written under the name the file imports its package as, so a file that writes `core.Run` imports `"core"`.
- There is no subtyping between any two types, and nothing converts implicitly.

**Errors**

- `unknown type "<name>"`. Its hint names the nearest type, as in `did you mean "string"?`, or else lists what a type can be: `the types are int, float, bool, string, duration, list[T], map[T], an enum or struct of this package or an imported one, and qualified types: a std package's types such as claude.Agent and fs.Error, and a plugin's handle types such as kanban.Card`.
- `` unknown type `queue` ``, and the same for `sandbox`, `scope` and `service`. Hint: ``built-in types live in core: write `core.Queue` ``. For `agent` and `reply` the hint names the kind's own type, ``an agent's type names its kind: write `claude.Agent`, `codex.Agent` or a plugin's `<leaf>.Agent` ``.
- `unknown type "afkd.<name>"`. Hint: `the core types are core.Run, core.Outcome, core.Scope, core.Service, core.Sandbox, core.Queue, core.Process_Result`, or the nearest of them.

### 2.2 Primitive types

| Type | Holds | Operators |
| --- | --- | --- |
| `int` | whole numbers from −2⁶³ to 2⁶³−1 | `+ - * /`, unary `-`, comparison and ordering |
| `float` | 64-bit IEEE doubles, never NaN or infinite | `+ - * /`, unary `-`, comparison and ordering |
| `bool` | `true` and `false` | `!`, `&&`, `\|\|`, comparison |
| `string` | UTF-8 text | `+` joins, comparison, byte-wise ordering |
| `duration` | whole milliseconds, 64-bit, negative too | `+` and `-` with a duration, unary `-`, comparison and ordering |

- Nothing converts implicitly. `float(n)` and `int(x)` convert between the number types; `int` drops the fraction, rounding toward zero, and fails the run when the result is outside the 64-bit range. Text becomes a number through `strconv.parse_int` and `strconv.parse_float` (chapter 14), and anything that interpolates becomes text through `"#{x}"` (§1.8).
- `len(s)` counts a string's characters, its Unicode scalar values, not its bytes.
- The operators are §3.

<!-- validate: steps -->
```afkd
done := 3
total := 4
ratio := float(done) / float(total)
budget := int(ratio * 7.0)
pause := 1m30s + 500ms
label := "#{done}/#{total} — 進捗"
if ratio >= 0.5 && pause < 2m {
  $ echo #{label} #{ratio} #{budget} #{pause}
}
```

The `$` line prints `3/4 — 進捗 0.75 5 1m31s`.

**Errors**

- `` expected float, found int ``, for an int where a float goes. Hint: `write 1.0`. The reverse, `float(1.5)`, is `expected int, found float`, whose hint is `write int(1.5), which drops the fraction`.
- `prelude function "int" is not a value`, and the same for `float`. Hint: `call it: int(…)`.
- The operator errors are §3.2's and §3.3's.

### 2.3 Lists and maps

- `list[T]` is an ordered sequence of `T`s, indexed from `0` (§3.6).
- `map[T]` maps string keys to `T` values. An enum value is a key too, read as its member's name (§2.4). Reading a key gives a `T?`, since the key may be missing (§2.6).
- A literal's items, or its values, share one type: the first item's. A `.member` item takes the enum a typed context gives, or the one the first item names.
- An empty `[ ]` or `{ }` takes its item type from where it stands: an argument, an assignment to a typed local or field, the other side of `+`. Where nothing gives it one, such as `x := [ ]`, it is an error.
- A list or map is copied on assignment and on every call (§2.12), and changed only through the name that holds it (§4.4).
- Maps iterate in byte-wise key order (§4.6). `len` counts items or entries, `contains` and `has_key` look for one (§3.3), and `+` joins two lists (§3.2).

<!-- validate: steps -->
```afkd
repos := [ "blog", "web-ui", "日本語サイト" ]
ports := { blog: 8789, "web-ui": 8788 }
served: map[bool] = { }
for repo in repos {
  served[repo] = has_key(ports, repo)
}
repos += [ "docs" ]
$ echo #{len(repos)} #{len(served)} #{ports["blog"] ?? 0}
```

**Errors**

- `list items share one type: expected <type>, found <type>`, and `map values share one type: …`. The hint writes the item as the first one's type where a literal can be, as in `write "3"`, and otherwise says `every item has the first item's type, <type>`.
- `cannot infer the item type of an empty list`, and `cannot infer the value type of an empty map`. Hint: `write it where its type is known, such as an argument or an assignment to a typed local`.
- `expected string, found int`, for a key that is not a string. Hint: `write "1"`.

### 2.4 Enums

```text
enum_decl = identifier '::' 'enum' '{' identifier { ',' identifier } [ ',' ] '}'
enum_val  = '.' identifier | qualified_name '.' identifier     (Target.staging, shared.Target.staging)
```

An enum is a closed set of names, declared at the top level of a package or in a block (chapter 5).

- The enum's name is `Ada_Case` and its members are `lower_snake` (§1.5). It has at least one member, no member twice, and no two members that differ only in case.
- **`.member`** is a value wherever the expected enum is known: an argument, a return value, a parameter's default, an assignment to a local or field that holds the enum, a struct literal's field, either side of `==` or `!=` whose other side is the enum, the second argument of `contains` over a list of it, and an item of a list whose item type is known. Elsewhere the value is written in full, `Target.staging`, or `shared.Target.staging` for another package's enum.
- Enum values compare with `==` and `!=`, only against values of the same enum, and are not ordered. They interpolate as the member's name, and they are list items and map keys.
- An enum and a `string` never convert into each other: `"#{t}"` is the member's name as a string.
- `Target` alone is a type, not a value, and no literal builds one.
- **afkd's and plugins' enums** are the sets afkd or a plugin defines for a setting or an argument. Code writes their values the same way, `at=.bottom`. A setting writes the bare word, `effort high`, because a setting's value is never a variable; a member of a config's own enum is a bare word in a schema instance's settings too (chapter 5).
- A set of strings is not a type: `target: "staging" | "production"` is an error whose hint is the enum to declare.

```afkd
import "core"
import "@acme/kanban"

Target :: enum { staging, production }

ship :: proc(target: Target) {
  if target == .production {
    $ ./deploy --prod
  }
  $ ./deploy --target #{target}
}

pick :: proc(urgent: bool) -> Target {
  if urgent { return .production }
  return .staging
}

release :: service(kanban) {
  board   "Releases — リリース"
  api_key "REPLACE_ME"
  token   "REPLACE_ME"

  on_run(run: core.Run, card: kanban.Card) {
    target := pick(contains(card.labels, "urgent"))
    ship(target)
    shipped := [ Target.staging, .production ]
    if contains(shipped, target) {
      _ = kanban.move_to(card, "Shipped — 出荷済み", at=.bottom)
    }
    $ echo #{card.title} went to #{target}
  }
}
```

**Errors**

- `an enum declares at least one member`. Hint: ``write its members: `Name :: enum { a, b }` ``.
- `member "<member>" is declared twice`, with a note at the first. Hint: `delete one`.
- `cannot tell which enum .<member> belongs to`. Hint: `write it in full: Target.staging`, or, when several enums have the member, `write it in full, as in Http.get or Method.get`.
- `<Enum> has no member "<member>"`. Hint: `did you mean Target.staging?`, or `its members are Target.staging and Target.production`, for a member written in full; for a bare `.member` they are `did you mean .staging?` and `its members are .staging and .production`.
- `expected Target, found string`, for a string where the enum goes. Hint: `write .staging`.
- `expected string, found Target`. Hint: `interpolate it: "#{t}"`.
- `cannot compare Target with string`. Hint: `write .production`. Between two enums it is `cannot compare Target with Http`, hint `compare values of one type`.
- `cannot order Target`. Hint: `enum values are not ordered: compare them with == or !=`.
- `enum "Target" is a type, not a value`. Hint: `write one of its members: Target.staging`.
- `a Target cannot be built from a literal`. Hint: `an enum value is Name.member, or .member where its type is known`.
- `.high is written bare in a setting`. Hint: `write effort high`.
- `unknown name "<word>"`, for a bare word as a plugin action's enum argument, with the note `an enum value is written with a leading dot`. Hint: `write .top`, or `did you mean .top?`.
- `expected enum { top, bottom }, found string`. Hint: `write .bottom`.
- `a type is not a set of strings`. Hint: ``declare an enum and name it here: `Target :: enum { staging, production }` ``, named after the parameter, field or proc.

### 2.5 Structs

```text
struct_decl = identifier '::' 'struct' '{' field { ',' field } [ ',' ] '}'
field       = identifier ':' type
struct_lit  = qualified_name '{' [ inits ] '}'
inits       = init { ',' init } [ ',' ]
init        = identifier ':' expr
```

- A struct is a record type: `Name :: struct { field: type, … }`, with at least one field. Its name is `Ada_Case`, its fields `lower_snake`, and its fields follow the comma rules of lists (§1.7).
- A literal is `Name{ field: value, … }`. Every field is required, a `T?` field included, which takes `nil` when it holds nothing; there are no defaults. A value shared by many literals belongs in a constant: `branch: MASTER`.
- A struct type goes wherever a type does: a parameter, a return value, a list or map item, another struct's field, a `T?`.
- `repo.path` reads a field. On a local or a parameter, `repo.branch = "main"` changes that copy only (§2.12). A constant of a struct type is immutable.
- `==` and `!=` compare every field. A struct compares only when all its fields do, so one holding a proc value, a `core.Process_Result` or a `core.Run` does not compare.
- A struct does not interpolate; interpolate a field. There are no methods, embedding or generics.
- A named settings object with defaults, optional fields or code of its own is a schema instance instead (chapter 5).

<!-- validate: decl -->
```afkd
Repo :: struct {
  path: string,
  branch: string,
  checks: list[string],
}

MASTER    :: "master"
AFKD_REPO :: Repo{ path: "/srv/afkd", branch: MASTER, checks: [ "cargo test --workspace" ] }

nightly :: proc(repo: Repo) {
  fetched := git.fetch("origin", repo.branch)
  if !fetched.ok { fail("git fetch: #{fetched.error}") }
  for check in repo.checks {
    r := sh(check, timeout=30m)
    if !r.ok { fail("#{check}: #{r.error}") }
  }
}

nightly_branch :: proc() -> Repo {
  copy := AFKD_REPO
  copy.branch = "nightly/#{AFKD_REPO.branch}"
  return copy
}
```

**Errors**

- `a struct declares at least one field`. Hint: ``write its fields: `Name :: struct { field: type, … }` ``.
- `field "<field>" is declared twice`, with a note at the first. Hint: `delete one`.
- `struct fields have no defaults`. Hint: `every field is required: set it in each literal, and share a value through a constant, as in branch: MASTER`.
- `Repo is missing field "checks"`, or `fields "branch" and "checks"`. Hint: `add checks: … to the literal; struct fields have no defaults`.
- `Repo has no field "<field>"`. Hint: `did you mean "path"?`, or `its fields are path, branch and checks`.
- `field "<field>" is set twice`, with a note at the first. Hint: `remove one of them`.
- `expected Repo, found map[string]`, for a map where the struct goes. Hint: `build a Repo with Repo{ … }`.
- `struct "Repo" is a type, not a value`. Hint: `build one with Repo{ … }`.
- `int is not a struct`, for a literal of a type that is not one. Hint: `a literal Name{ field: value } builds a struct, declared with Name :: struct { … }`.
- `cannot assign to constant "AFKD_REPO"`. Hint: `constants are immutable; copy it into a local with :=`.
- `cannot compare Repo with Other`. Hint: `compare values of one type`. A struct with a field that does not compare gives `Job values cannot be compared`, hint `compare their fields one by one`.
- `` trailing `,` in a one-line field list `` and `` missing trailing `,` in a multi-line field list ``, as for lists.

### 2.6 Optional types and nil

`nil` is the only absence, and only a `T?` holds it. A plain `T` is never `nil`, so a value of it needs no check.

- **Writing.** Any type `T` has an optional form `T?`: a parameter, a return value (one of several too), a struct field, a local, and a list or map item may be one. `T??` is an error. `?` binds to the nearest type, so `list[string]?` is an optional list and `list[string?]` a list of optional strings.
- **Fitting.** A `T` fits where a `T?` is expected; a `T?` does not fit where a `T` is. `nil` is a value only where a `T?` is expected (§1.7), so `x := nil` is an error: `nil` gives a local no type.
- **Using.** Reading a field of a `T?`, indexing or iterating it, calling it, passing it for a `T`, interpolating it, and using it as an operand or a condition are errors. Check it first, or give a fallback with `??` (§3.5).
- **Narrowing.** Inside `if x != nil { … }`, `x` is a `T`. So it is in the `else` of `if x == nil`, and in the rest of a block after `if x == nil { return }` or `{ fail(…) }` with no `else`. The condition may combine checks with `&&`, `||`, `!` and parentheses: `x` is narrowed on the right of `x != nil && …`, and after `if a == nil || b == nil { return }`.
- Only a local or a parameter narrows, never a field path such as `a.b`: copy it into a local first. An `=` to the local, or a destructuring that assigns it, ends the narrowing from there on, and a `for` whose body assigns it anywhere has it un-narrowed in the whole loop. `x += 1` keeps it, and so does writing a field through it, `x.f = v`.
- **Reads that may be nil.** A map read `m["k"]` or `m[k]` is a `T?` for a map of `T`. `env.get(name)` is a `string?`: an unset variable is `nil`, and an empty one is `""`.
- **Reads that are not.** A key path of literal keys off a constant, `SITES["blog"]["dir"]`, is a plain `T`: its keys are checked at load, so a missing one is a load error. Parentheses do not change that. A computed key, a key held in a name, and a read off a local, a parameter or a literal are `T?`.
- **Comparing.** A `T?` compares with `nil`, with a `T` and with another `T?`. `x == nil` with a plain `T` is an error, and so is `nil == nil`.
- **`nil` is absence only.** A `T?` says a value is not there, never that something failed. A failure is an error value (§2.9).

<!-- validate: decl -->
```afkd
Problem :: struct {
  reason: string,
  hint: string?,
}

check :: proc(path: string) -> (int, Problem?) {
  if !fs.is_file(path) {
    return 0, Problem{ reason: "missing: #{path}", hint: nil }
  }
  return 1, nil
}

report :: proc(path: string, name: string?) {
  n, problem := check(path)
  if problem != nil {
    fail(problem.reason)
  }
  label := name ?? "unnamed — 名前なし"
  branch := env.get("BRANCH")
  if branch == nil {
    return
  }
  $ echo #{n} #{label} #{branch}
}
```

**Errors**

- `a type is optional once`, for `T??`. Hint: `` write `int?` ``.
- `expected string, found string?`. Its hint shows the check and the fallback: `maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …`. For a read that is not a name it is `m["k"] may be nil: give a fallback with m["k"] ?? …, or copy it into a local and check that: x := m["k"], then if x != nil { … }`.
- `expected string, found nil`. Its hint makes the place optional: `declare s: string? to take nil, then check it with if s != nil { … }`, or `make field path of Repo a string? to hold nil`.
- `cannot read .<field> of a <type>?, which may be nil`. Hint: `check it first: if problem != nil { … problem.reason … }`, or, for a field path, `copy it into a local and check that: x := a.b, then if x != nil { … }`.
- `cannot index a list[string]?, which may be nil`, and `cannot iterate …`, `cannot call …`, `cannot order int?` and `cannot apply + to int? and int`, each with the check-or-fallback hint.
- `a condition is a bool, found bool?`. Hint: `flag may be nil: give a fallback, flag ?? false`.
- `<name> is a string, which is never nil`. Hint: `only a T? may be nil, and a string always holds a value: drop the comparison`.
- `nil compared with nil`. Hint: `compare a T? value with nil: if x != nil { … }`.
- `nil has no type of its own`, for `x := nil`. Hint: `x := takes its type from its value: start x from a T? (a T? parameter, a proc that returns T?, env.get(name), a map read m[k]), then check it with if x != nil { … } or read it with x ?? …`.

### 2.7 Proc types

```text
proc_type = 'proc' '(' [ param { ',' param } [ ',' ] ] ')' [ '->' returns ]
param     = identifier ':' type
returns   = type | '(' type { ',' type } ')'
```

A proc type is the type of a proc value: a named proc used as a value, of the signature it declares. Declaring procs, and which procs are values, is chapter 6.

- A proc type goes wherever a type does: a parameter, a return value, an annotated local, a struct field, a list or map item, a `T?`.
- Its parameters are written `name: T`, but only their types count: `proc(dir: string) -> bool` and `proc(d: string) -> bool` are one type. It has no defaults and no `~` parameters. Two proc types are the same when their parameter types, in order, and their return types are.
- A return arrow after a proc type belongs to it: `proc() -> proc(x: int) -> bool` returns a proc.
- `?` binds to the nearest type: `proc() -> bool?` returns a `bool?`, `proc()?` is an optional proc that returns nothing, and an optional proc that returns something is written `(proc() -> bool)?`. A type in parentheses is the type itself, and `afkd fmt` drops parentheses that change nothing.
- Several return values are not one optional type: `-> (A, B)?` is an error.
- A proc value is called as a proc is, its arguments positional only (§3.7). It never compares and never interpolates; a `proc(…)?` compares with `nil` only.

```afkd
Check :: struct {
  name: string,
  run: proc(dir: string) -> bool,
}

CHECKS :: [ Check{ name: "lint", run: lint }, Check{ name: "test", run: run_tests } ]

lint :: proc(dir: string) -> bool {
  return sh([ "make", "-C", dir, "lint" ]).ok
}

run_tests :: proc(d: string) -> bool {
  return sh([ "cargo", "test", "--manifest-path", "#{d}/Cargo.toml" ], timeout=30m).ok
}

run_all :: proc(dir: string, on_fail: proc(name: string)? = nil) {
  for c in CHECKS {
    if !c.run(dir) {
      if on_fail != nil { on_fail(c.name) }
      fail("#{c.name} failed in #{dir}")
    }
  }
}
```

`run_tests` names its parameter `d`, and still fits `run`'s type.

**Errors**

- `expected proc(b: int) -> bool, found proc(a: string) -> bool`, for a proc of another signature.
- `several return values are not optional together`. Hint: ``write `(proc(repo: string) -> (int, string?))?` for a proc that may be nil, or `-> (int?, string?)` for values that may be nil``, with the types written out.
- `a type is optional once`, for `(proc()?)?`. Hint: `` write `proc()?` ``.
- `expected proc(dir: string) -> bool, found nil`. Hint: `make local x a (proc(dir: string) -> bool)? to hold nil`.
- `proc(dir: string) -> bool values cannot be compared`. Hint: `a proc value is code, not data, so it never compares; a proc(…)? compares only with nil`.
- `cannot interpolate a proc(dir: string) -> bool`. Hint: `a proc value is code, not text: interpolate a name kept beside it`.

### 2.8 Core and agent types

The runtime's own values have types in `import "core"`, a webhook's request in `import "core:webhook"`, and each compiled-in agent kind's in its vendor package, `import "vendor:claude"` and `import "vendor:codex"`.

| Type | Fields | Comes from |
| --- | --- | --- |
| `core.Run` | `id`, `scratch_dir` | a run's slots (chapter 10) |
| `core.Outcome` | `ok`, `duration`, `error` | a tracker's `on_done`, `on_park` and `on_fail` hooks (chapter 11) |
| `core.Process_Result` | `ok`, `code`, `stdout`, `stderr`, `error`, `duration` | `sh`, `git.fetch`, and a `$` command used as a value (§4.10) |
| `core.Service` | `name` | `self` and a reference to a service |
| `core.Sandbox` | none | a reference to a sandbox |
| `core.Queue` | none | a reference to a queue |
| `core.Scope` | none | a withable, valid only directly after `with` (§4.12) |
| `webhook.Request` | `method`, `path`, `body`, `headers` | a webhook service's `on_run` |
| `claude.Agent`, `codex.Agent` | none | a reference to an agent of the kind |
| `claude.Reply` | `ok`, `text`, `duration`, `error`, `cost`, `turns`, `session` | a send to a claude agent (chapter 7) |
| `codex.Reply` | `ok`, `text`, `duration`, `error`, `turns`, `session` | a send to a codex agent |
| `claude.Session`, `codex.Session` | none | `claude.session_open`, `codex.session_open` |
| `<leaf>.Agent`, `<leaf>.Reply` | the reply: `ok`, `text`, `duration`, `error`, and the fields the plugin declares | an agent of a plugin's main worker kind; `<leaf>.<Kind>_Agent` and `<leaf>.<Kind>_Reply` for its other kinds |

A `core.Process_Result` tells how a program ran:

- `ok` is whether it exited 0.
- `code` is the exit status: `127` for a program that does not exist and `126` for a file that is not executable, as the shell reports them, and `-1` when there is none, after a timeout or a signal.
- `stdout` and `stderr` are the program's output, empty when the call did not capture it.
- `error` says why the call failed, such as `exit status 1` or `timed out after 10m`, and is empty when `ok`.
- `duration` is the call's wall time.

The other rules:

- Every type in the table but `core.Scope` is an ordinary type: a parameter, a return value, a struct field, a list or map item, a `T?` and a local may each be one, and it is copied like every value. `core.Scope` is never any of them.
- No literal builds one: these values come from slot parameters, calls and sends. Their fields are read-only.
- There is no subtyping: a `codex.Reply` does not fit a `claude.Reply`, nor a `codex.Agent` a `claude.Agent`. There is no kind-neutral agent or reply type, so a parameter that takes an agent names its kind.
- `afkd` names nothing: it is free as a name, and `afkd.Run` is an unknown type.

<!-- validate: decl -->
```afkd
Ran :: struct {
  result: core.Process_Result,
  replies: list[claude.Reply],
  last: codex.Reply?,
}

check :: proc(r: core.Process_Result) -> bool {
  if !r.ok {
    $ ./notify.sh #{r.error}
  }
  return r.ok
}

spent :: proc(ran: Ran) -> float {
  total := 0.0
  for reply in ran.replies {
    total += reply.cost
  }
  return total
}
```

**Errors**

- `core.Scope cannot be a parameter or return type`, and `core.Scope cannot be a struct field's type`. Hint: `a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }`.
- `a core.Run cannot be built from a literal`. Hint: `built-in values come from slot parameters, calls and sends`.
- `fields of core.Process_Result are read-only`. Hint: `copy it into a local with :=`.
- `core.Process_Result has no field "<field>"`. Hint: `its fields are ok, code, stdout, stderr, error and duration`.
- `codex.Reply has no field "cost"`, with the note `cost is a field of claude.Reply`. Hint: `read it from a claude.Reply`.
- `expected claude.Agent, found codex.Agent`.
- `unknown type "core.Agent"`. Hint: `an agent's type names its kind: claude.Agent from import "vendor:claude", codex.Agent from import "vendor:codex", or a plugin worker kind's <leaf>.Agent`.
- `unknown type "core.Reply"`. Hint: `a reply's type names its kind: claude.Reply from import "vendor:claude", codex.Reply from import "vendor:codex", or a plugin worker kind's <leaf>.Reply`.
- `core.Process_Result values cannot be compared`. Hint: `compare their fields one by one`.

### 2.9 Error types

A call that can fail returns its failure as a value: its package's error type, `E?`, last, after its value if it has one. It is `nil` when the call worked. A program's exit status is data rather than a failure, so a call that runs a program returns a `core.Process_Result` instead (§2.8).

| Type | Fields | Returned by |
| --- | --- | --- |
| `fs.Error` | `message`, `path` | `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, and `fs.read_file` beside its text |
| `git.Error` | `message` | `git.is_merged`, beside its answer |
| `daemon.Error` | `message`, `service` | every `daemon.*` call |
| `strconv.Error` | `message` | `strconv.parse_int` and `strconv.parse_float`, beside the number |
| `<leaf>.Error` | `message` | every action of a plugin, such as `kanban.Error` |

- `message` is why the call failed, in words. `path` is the path as the call was given it. `service` names the service a `daemon` call named, and is `""` for a call that names none.
- An error is tested against `nil`, which narrows it (§2.6). It has no `ok` and no `duration`, it never compares with another error, it does not interpolate (write `#{err.message}`), and no literal builds one.
- An error type is an ordinary type, as §2.8's are: a parameter, a return value, a field, a `T?`.
- When a failure ends the run, and when it does not, is §4.13.

<!-- validate: steps -->
```afkd
err := fs.make_dir("cache/日本", parents=true)
if err != nil { fail("cannot make #{err.path}: #{err.message}") }
text, read_err := fs.read_file("notes/今日.md")
if read_err != nil {
  text = "0"
}
n, parse_err := strconv.parse_int(text)
if parse_err != nil { n = 0 }
$ echo #{n}
```

**Errors**

- `fs.Error? has no field "ok"`. Hint, for a local `err`: `a call that can fail returns its error, nil when it worked: test err == nil, and read err.message once err != nil`. For a field read straight off the call it adds the local: `a call that can fail returns its error, nil when it worked: copy it into a local, err := fs.make_dir("cache"), then test err == nil, and read err.message once err != nil`.
- `fs.Error has no field "<field>"`. Hint: `its fields are message and path`.
- `fs.Error? values cannot be compared`. Hint: `an error compares only with nil: err != nil`.
- `a condition is a bool, found kanban.Error?`. Hint: `compare it with nil: moved != nil`.
- `cannot interpolate an fs.Error`. Hint: `interpolate one of its fields: #{err.<field>}`. Before the check it is `cannot interpolate an fs.Error?`, hint `err is nil when the call worked: check it first, then read a field: if err != nil { … #{err.message} … }`.
- `unknown type "fs.Eror"`. Hint: `fs's only type is fs.Error`.
- `unknown type "afkd.Result"`. Hint: `a call that can fail returns its package's error, nil when it worked: fs.Error, git.Error, daemon.Error, strconv.Error, or <plugin>.Error for a plugin's actions`.

### 2.10 Plugin handle types

A handle is an item a plugin hands over, such as a tracker's card. Its type is declared in the plugin's manifest, never in a config, and is named under the plugin's leaf: `kanban.Card`. Handle types are `Ada_Case`.

- A handle has the read-only fields its manifest declares, each of its declared type, and every handle has `id`, the plugin's own id for the item, and `key`, the key afkd holds it under.
- A handle carries the values the plugin sent when it handed the item over, fixed for the run.
- Handles are passed, returned, stored in locals, struct fields, lists and maps, and compared: `==` is true when two name the same item.
- No literal builds a handle: it arrives as a slot parameter or from an action.
- A plugin's actions take the handle they act on as an argument: `kanban.move_to(card, "Review", at=.top)`.
- A handle does not interpolate; interpolate a field, `#{card.title}`.

```afkd
import "core"
import "@acme/kanban"

triage :: service(kanban) {
  board   "Engineering — エンジニアリング"
  api_key "REPLACE_ME"
  token   "REPLACE_ME"

  on_run(run: core.Run, card: kanban.Card) {
    if contains(card.labels, "bug") {
      note(card, "Triaged as a bug: #{card.title}")
    }
    $ ./triage --card #{card.key} --url #{card.url}
  }
}

note :: proc(card: kanban.Card, text: string) {
  err := kanban.comment(card, text)
  if err != nil { fail(err.message) }
}
```

**Errors**

- `a kanban.Card cannot be built from a literal`. Hint: `a handle comes from a slot parameter or a plugin action`.
- `expected kanban.Pull_Request, found kanban.Card`.
- `fields of kanban.Card are read-only`. Hint: `copy it into a local with :=`.
- `kanban.Card has no field "<field>"`. Hint: `did you mean "title"?`, or `its fields are id, key, title and url`.
- `cannot interpolate a kanban.Card`. Hint: `interpolate one of its fields: #{card.<field>}`.
- `plugin kanban has no handle type "<name>"`. Hint: `did you mean "kanban.Card"?`, or a list of the plugin's types.
- Fails the run when code reads a declared field the plugin did not send, naming the plugin and the field.

### 2.11 Inference and annotation

- A constant takes the type of its value and is never annotated.
- A local takes the type of its value, `name := value`, or carries an annotation, `name: T = value`, which its value must fit (§4.3). An annotation is how a local holds a type its value does not show: `hint: string? = nil`, `items: list[string] = [ ]`.
- A parameter has a type, a default, or both: `tries: int`, `tries := 3`, `tries: int = 3`. An enum parameter's default and an optional parameter need the annotation: `target: Target = .staging`, `hint: string? = nil`.
- A proc that returns a value declares `-> T`, or `-> (A, B)` for several (chapter 6).
- An empty list or map literal takes its item type from where it stands (§2.3).
- `afkd fmt` keeps a local's annotation as written.

<!-- validate: steps -->
```afkd
tries := 3
ratio: float = 1.5
items: list[string] = [ ]
seen: map[int] = { }
maybe: string? = nil
reply: claude.Reply = reviewer <- "Review the diff — 差分を確認して"
if !reply.ok { fail(reply.error) }
$ echo #{tries} #{ratio} #{len(items)} #{len(seen)} #{maybe ?? "none"}
```

**Errors**

- `parameter <name> needs a type or a default`, as in ``parameter `a` needs a type or a default``. Hint: ``write `a: T`, `a := default` or `a: T = default` ``.
- `expected float, found int`, with a note at the local's declaration. Hint: `write 1.0`.
- `` expected `=` and the local's value, found a line break ``, for `name: T` alone. Hint: ``a local needs a value: write `name: T = value` ``.
- `cannot infer the item type of an empty list` (§2.3).

### 2.12 Value semantics

Every value is copied on assignment and on every call. Nothing is shared between two names.

- A proc never changes its caller's variables. Changing a parameter changes the proc's copy.
- A collection changes only through the name that holds it: `m["k"] = v`, `xs[0] = v`, `xs += [ item ]`, `delete_key(m, "k")` (§4.4). A collection a call returns is a copy that no name holds, so it cannot be changed in place.
- A constant never changes; copy it into a local to change the copy.
- Handles and sessions are values too, but a copy names the same item or conversation as the original.

<!-- validate: steps -->
```afkd
sites := [ "blog", "web-ui" ]
mirror := sites
mirror += [ "日本語サイト" ]
ports := { blog: 8789 }
ports["web-ui"] = 8788
delete_key(ports, "blog")
$ echo #{len(sites)} #{len(mirror)} #{len(ports)}
```

The `$` line prints `2 3 1`.

**Errors**

- `cannot assign to this expression`, for a write into a value no name holds. Hint: ``assign to a local, or into its fields, keys and indexes: `s.field = v`, `m["k"] = v`, `xs[i] = v` ``.
- `cannot assign to constant "<name>"`. Hint: `constants are immutable; copy it into a local with :=`.

## 3. Expressions

### 3.1 Precedence

From tightest to loosest:

| Level | Operators | Operands |
| --- | --- | --- |
| 1 | literals, names, `( … )`, a call `f(…)`, a field `a.b`, an index `a[i]`, a struct literal `Name{ … }` | |
| 2 | unary `-`, unary `!` | `-` on an `int`, `float` or `duration`; `!` on a `bool` |
| 3 | `*` `/` | two `int`s, or two `float`s |
| 4 | `+` `-` | §3.2 |
| 5 | `??` | a `T?` on the left (§3.5) |
| 6 | `==` `!=` `<` `<=` `>` `>=` | §3.3; never chained |
| 7 | `&&` | `bool`s, short-circuit |
| 8 | `\|\|` | `bool`s, short-circuit |
| 9 | `<-` | a send: an agent on the left, the prompt on the right (chapter 7) |

```text
expr       = or_expr [ '<-' expr ]
or_expr    = and_expr { '||' and_expr }
and_expr   = comparison { '&&' comparison }
comparison = coalesce [ ( '==' | '!=' | '<' | '<=' | '>' | '>=' ) coalesce ]
coalesce   = sum { '??' sum }
sum        = product { ( '+' | '-' ) product }
product    = unary { ( '*' | '/' ) unary }
unary      = ( '-' | '!' ) unary | postfix
postfix    = primary { '.' identifier | '[' expr ']' | '(' [ args ] ')' | '{' [ inits ] '}' }   (§3.6, §3.7, §2.5)
primary    = literal | identifier | enum_lit | '(' expr ')'
```

- Operators on one level associate left to right: `a - b - c` is `(a - b) - c`, and `a ?? b ?? c` is `(a ?? b) ?? c`.
- `!` binds tighter than comparison: `!a == b` is `(!a) == b`. Write `!(a == b)`, or `a != b`. `!` applies to a whole call, so `!contains(xs, x)` needs no parentheses.
- Comparisons do not chain: `a < b < c` is an error.
- `+` binds tighter than `??`, and `??` tighter than comparison: `n ?? 0 + 1` is `n ?? (0 + 1)`, and `n ?? 0 > 3` is `(n ?? 0) > 3`.
- `&&` and `||` inside the text of a `$` line or an `sh("…")` string are the shell's.

**Errors**

- `comparisons do not chain`, once per chain. Hint: ``join them with `&&`: `a < b && b < c` ``.
- `` unexpected `|` ``. Hint: ``` `||` is logical or ```. And `` unexpected `&` ``, hint ``` `&&` is logical and ```.
- `` unexpected `?` ``, for a `?:` conditional. Hint: ``` `??` gives a fallback for nil; `T?` is an optional type ```.
- `` unexpected character `%` ``. Hint: `delete it`. There is no `%`, no `++` and no bit operator.
- `` unexpected `..<` ``, outside a `for` head. Hint: ``` `..<` makes a range only in a `for` head: `for i in 0..<n` ```.
- `` expected an expression, found `<token>` ``.

### 3.2 Arithmetic and joining

- `int` takes `+ - * /` and unary `-`. `/` truncates toward zero.
- `float` takes `+ - * /` and unary `-`. `/` is true division.
- `duration` takes `+` and `-` with another duration, and unary `-`. There is no `*` or `/` on durations.
- `int` and `float` never mix: `1 + 0.5` is an error, written `float(1) + 0.5`. Nor does either mix with a duration.
- `string + string` joins two strings: `BASE + "/api"`. Nothing else joins a string: `"n=" + 3` is an error, and interpolation, `"n=#{n}"`, is how a string is built from another type. `-`, `*` and `/` take no strings.
- `list + list` joins two lists of the same item type into a new list.

<!-- validate: steps -->
```afkd
done := 7
total := 9
percent := done * 100 / total
ratio := float(done) / float(total)
eta := 4m30s - 30s + 1h
label := "build " + "#{done}" + " of #{total} — ビルド"
checks := [ "cargo fmt --check" ] + [ "cargo test --workspace" ]
$ echo #{percent} #{ratio} #{eta} #{label} #{len(checks)}
```

`percent` is `77`, and `eta` interpolates as `1h4m`.

**Errors**

- `cannot apply + to int and float`, and the same for `-`, `*`, `/` and the other order. The hint converts the int side: ``write `float(1) + 0.5` ``, or ``convert the int side with `float(…)` ``.
- `cannot apply + to int and duration`, and other operands `+` does not take. Hint: `+ takes two ints, two floats, two durations, two strings or two lists`.
- `cannot apply - to string and string`. Hint: `- takes two ints, two floats or two durations`.
- `cannot apply * to duration and int`. Hint: `* takes two ints or two floats`.
- `cannot apply - to string`, for a unary `-`. Hint: `- negates an int, float or duration`.
- `cannot apply + to string and int`. The hint writes one interpolated string: `write "n=3"`, `write "n=#{count}"`, `write "#{count}x"`.
- `cannot apply + to list[string] and list[int]`, and `cannot apply + to list[string] and string`, with the hint of `+`.
- Fails the run on an int or float division by zero, `0.0 / 0.0` included (`division by zero`), and on a result past the 64-bit range (`integer overflow`, `float overflow`, `duration overflow`). In a constant, each of these is a load error with the same message.

### 3.3 Comparison

- `==` and `!=` compare two values of one type: ints, floats, bools, strings, durations, values of one enum, lists and maps (item by item), structs (field by field), handles (the same item) and references to definitions (the same definition). `-0.0 == 0.0`, and `90m == 1h30m`.
- `<`, `<=`, `>` and `>=` order ints, floats, durations and strings. Strings order byte-wise.
- Two values of different types never compare, an int and a float included: convert one.
- A `T?` compares with `nil`, with a `T` and with another `T?`. `nil` equals only `nil`.
- Some values never compare: proc values, a `core.Process_Result`, a `core.Run`, errors (only with `nil`), and a struct with such a field.
- There is no membership operator. `contains(xs, x)` tests whether an item of a list equals `x`, and `has_key(m, key)` whether a map holds a key. `x` is typed as the list's item, so a `.member` takes the list's enum. Both are calls, so neither is known at load, and a constant cannot use one.

<!-- validate: steps -->
```afkd
branches := [ "master", "release/2.0", "feat/日本語" ]
owners := { blog: "ada", "web-ui": "グレース" }
branch := env.get("BRANCH") ?? "master"
if contains(branches, branch) && !has_key(owners, "docs") {
  $ echo #{branch} is tracked
}
if "release/1.9" < "release/2.0" && 90m == 1h30m && -0.0 == 0.0 {
  $ echo ordered
}
```

**Errors**

- `cannot compare int with string`. Hint: `compare values of one type`. For an int and a float the hint converts one side: ``write `float(n) < 0.5` ``.
- `cannot order list[string]`. Hint: `<, <=, > and >= take ints, floats, durations and strings`.
- `core.Process_Result values cannot be compared`, and the same for other values that do not compare. Hint: `compare their fields one by one`.
- `in is not an operator; test membership with a call`, for `x in xs`. The hint writes the call: `write has_key(counts, t)`, `write contains(TARGETS, .staging)`, or, for `!(x in xs)`, `write !contains(xs, x)`. When the right side's type is not known it names both: `write has_key(m, x) over a map, or contains(m, x) over a list`.
- `cannot compare int with string`, for a `contains` item of another type. Hint: `the second argument of contains is one item of the list`.
- `expected a list, found string`, for `contains`; `expected a map, found list[string]`, for `has_key`.
- `a constant must be known at load: a call is not`, for `contains`, `has_key` or `len` in a constant. Hint: `a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals`.
- The `nil` comparisons' errors are §2.6's.

### 3.4 Conditions and logical operators

- A condition, the operands of `&&` and `||`, and the operand of `!` are `bool`s. Nothing else is true or false: there is no truthiness for strings, numbers, lists, maps, results, replies or errors.
- `&&` and `||` short-circuit: the right side is evaluated only when the left does not decide the result.

<!-- validate: steps -->
```afkd
name := env.get("RELEASE_NAME") ?? ""
notes := [ "fix the café menu", "日本語の翻訳" ]
if name != "" && len(notes) > 0 || sh("test -f RELEASE.md").ok {
  $ echo releasing #{name}
}
```

**Errors**

- `a condition is a bool, found <type>`. The hint says how to make one: `compare it: name != ""`, `compare it: len(xs) > 0`, `test its length: len(xs) > 0` for a list, `test whether it succeeded: sh("cargo test").ok` for a result or a reply, `compare it with nil: moved != nil` for an error, and `flag may be nil: give a fallback, flag ?? false` for a `bool?`.

### 3.5 Fallback

`left ?? right` is `left`, or `right` when `left` is `nil`.

- The left side is a `T?`: a `T?` local, parameter, field or call, a map read, or `env.get(name)`. A side that is never `nil`, such as `false` or a constant read `SITES["blog"]`, is an error: `??` is not a falsy check, and an empty string is kept.
- The right side is a `T`, and so is the result. A right side that is a `T?` makes the result a `T?`, which is how `a ?? b ?? c` chains.
- `x ?? nil` is an error, since it says nothing.
- The right side may be `fail(…)` (§4.9): `branch := state["branch"] ?? fail("no branch")` is a plain `string`, and the `fail` runs only when the left side is `nil`.
- `??` reads absence, never a failure. On a call that hands its failure back as a value, such as `strconv.parse_int(s)` or `fs.read_file(p)`, it is an error (§4.13).

<!-- validate: steps -->
```afkd
hook := env.get("HOOK_API") ?? "dev-hook"
ports := { web: 8788 }
port := ports["api"] ?? 8789
alias: string? = nil
label := alias ?? env.get("USER") ?? "unnamed — 名無し"
state := { branch: "feat/café" }
branch := state["branch"] ?? fail("no branch in the state")
$ echo #{hook} #{port} #{label} #{branch}
```

**Errors**

- `the left side of ?? is never nil`. Hint: `?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)`.
- `expected string, found nil`, for `x ?? nil`. Hint: `only a string? holds nil; a string never does`.
- `expected string, found int`, for a fallback of another type. Hint: `write "1"`.
- `?? cannot read the error strconv.parse_int returns`. Hint: `destructure it and check the error: n, err := strconv.parse_int(…), then if err != nil { n = 0 }`.

### 3.6 Field access and indexing

```text
field = postfix '.' identifier
index = postfix '[' expr ']'
```

- `a.b` reads a field of a struct, a schema instance, a handle or a built-in value (§2.5, §2.8, §2.10). On a package, a std package or a plugin it selects a member: `shared.REPO`, `fs.read_file`, `kanban.Card`. On a service, `.1` selects an instance copy (chapter 10).
- `m[key]` reads a map's key, whatever the key: `m["blog"]`, `m[name]`, `m["web-ui"]`, `m["#{repo}-dir"]`. In code, `m.b` on a map is an error: a dot never reads a key. A setting's value may read `m.b` (chapter 5).
- A key read is a `T?` (§2.6), except a path of literal keys off a constant, `SITES["blog"]["dir"]`, which is a plain `T` whose keys are checked at load.
- `xs[i]` indexes a list from `0`. A negative or out-of-range index fails the run, and in a constant it is a load error.

<!-- validate: decl -->
```afkd
SITES :: {
  blog: { dir: "/srv/blog", owner: "ada" },
  "web-ui": { dir: "/srv/web ui", owner: "グレース" },
}

BLOG_DIR :: SITES["blog"]["dir"]

owner_of :: proc(site: string) -> string {
  entry := SITES[site]
  if entry == nil {
    fail("no site #{site}")
  }
  return entry["owner"] ?? "nobody"
}

first_check :: proc(checks: list[string]) -> string {
  if len(checks) == 0 { return "" }
  return checks[0]
}
```

**Errors**

- `a map key is read with brackets`, once per path. Its hint writes the whole path in brackets: `write SITES["blog"]["dir"]`, or for a write, `write m["b"] = "v"`.
- `constant map SITES has no key "<key>"`. Hint: `did you mean "blog"?`, or `its keys are blog`.
- `index 5 is out of range for a list of 3 items`, in a constant. Hint: `its indexes are 0 to 2`. At run time the same message fails the run.
- `.1 selects a service's instance copy`, with the note `this is a map[string]`. Hint: `drop .1`.
- `package shared is not a value`, and `std namespace fs is not a value` and `plugin kanban is not a value`. Hint: `name one of its members, as in shared.<name>`.
- `package shared has no name "<name>"`, and `std namespace fs has no member "<name>"`. The hint names the nearest, or lists the members.
- `env[…] is now env.get(…)`, and `env.HOME is now env.get("HOME")`. Hint: `write env.get("HOME")`.
- The `nil` errors of reading through a `T?` are §2.6's.

### 3.7 Calls

```text
call = postfix '(' [ args ] ')'
args = arg { ',' arg } [ ',' ]
arg  = expr | identifier '=' expr
```

- Procs, values of a proc type, the prelude's functions, the std packages' functions and plugins' actions are callable. Agents are sent to with `<-` (chapter 7), never called.
- Arguments bind positionally, in order. A parameter declared with `~` is named-only, and is always passed as `name=value`: `sh("make", timeout=5m)`. A named argument follows every positional one.
- An argument list over several lines follows the comma rules of lists (§1.7).
- A value of a proc type is called as a proc is, `step(dir)` or `c.run(dir)`, its arguments positional only, since a proc type's parameter names do not count (§2.7).
- A call is an expression. A call that returns nothing stands only as a statement.
- A call to a proc that returns several values stands only on the right of a destructuring, `a, b := f()` or `a, b = f()`, or of `_ = f()`. Its values are never spread: `g(f())` and `return f()` pass one value. The std calls that return a value and their package's error, `fs.read_file`, `git.is_merged`, `strconv.parse_int` and `strconv.parse_float`, are such calls.
- A call never fails the run by itself: its failure is a value the caller reads (§4.13). A call whose value is never used is a warning (§4.2).

<!-- validate: decl -->
```afkd
retry :: proc(cmd: string, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    if sh(cmd, timeout=20m).ok { return true }
    time.sleep(pause)
  }
  return false
}

split :: proc(line: string) -> (string, string) {
  return line, "日本 ✓"
}

nightly :: proc() {
  if !retry("cargo test --workspace", 5, pause=1m) {
    fail("the tests never passed")
  }
  head, _ := split("release notes — リリース")
  _ = sh([ "git", "tag", "--annotate", "nightly", "--message", head ], timeout=1m)
}
```

**Errors**

- `<callee> has no parameter "<name>"`, as in `sh has no parameter "timout"`. Hint: `did you mean "timeout"?`, or `its parameters are card, list and at`.
- `missing argument <name> of <callee>`, or `missing arguments target and version of deploy`, with a note at the declaration.
- `<name> is passed twice`, with a note at the first. Hint: `remove one of them`.
- `<name> is positional`, for a positional parameter passed by name. Hint: `pass it without the name: "cargo test"`.
- `<name> is named-only`, for a `~` parameter passed by position. Hint: `pass it by name: timeout=5m`.
- `a positional argument cannot follow a named one`. Hint: `pass positional arguments first`.
- `<callee> takes 1 positional argument`. Hint: `remove the extra argument`.
- `expected string, found int`, for an argument of the wrong type, with a note at the parameter.
- `agent "<name>" is sent to, not called`. Hint: `send it a prompt: critic <- prompt`.
- `<kind> "<name>" is not callable`, as in `constant "LIMIT" is not callable`, with the note `only procs, prelude functions, std functions and plugin actions are called`. Hint: `remove the ( ) to read it: LIMIT`.
- `<callee> returns 2 values, where one value is expected`. Hint: `destructure them first, one name per value: a, b := split(…)`, and for the std calls `text, err := fs.read_file(…)`, `merged, err := git.is_merged(…)` or `n, err := strconv.parse_int(…)`.
- `<callee> returns nothing, so it is a statement only`. Hint: `call it on a line of its own`.
- `plugin kanban has no action "<name>"`. Hint: `its actions are add_label, add_member, comment or move_to`, or the nearest.
- `prelude function "sh" is not a value`, and `fs.read_file is a function`, for a function read without a call. Hint: `call it: sh(…)`.
- `fs.read is now fs.read_file`. Hint: `write fs.read_file`.
- `` missing `,` between arguments ``. Hint: ``separate arguments with `,` ``. And `` trailing `,` in a one-line argument list `` and `` missing trailing `,` in a multi-line argument list ``, as for lists.

## 4. Statements

Statements stand in proc bodies and in code slots, and run in order. The top level of a file holds imports, declarations and the `daemon` block, never a statement.

```text
statement = local | assignment | expr_stmt | if_stmt | for_stmt | 'break'
          | return_stmt | shell_line | parallel_stmt | with_stmt | block
          | local_declaration                              (chapter 5)
```

### 4.1 Blocks

```text
block = '{' { statement } '}'
```

- `{ … }` groups statements and opens a scope. A local declared in a block is visible from its declaration to the block's end, and nowhere else.
- A bare block is a statement of its own. Its main use is grouping several statements into one `parallel` branch (§4.11).
- A block may also hold `::` declarations, which are visible in the whole block (chapter 5).

<!-- validate: steps -->
```afkd
{
  draft := "notes/下書き.md"
  _ = fs.write_file(draft, "# Draft\n")
}
draft := "notes/final.md"
$ echo #{draft}
```

The second `draft` is a new local: the first one ended with its block.

**Errors**

- `` expected a declaration, found `if` ``, and the same for any statement at the top level of a file.
- `` unclosed `{` `` and `` unmatched `}` `` (§1.3).

### 4.2 Expression statements

```text
expr_stmt = call | send
```

- An expression standing alone as a statement is a call or a send. Anything else, such as `x + 1` or a string, is an error.
- A call or a send standing alone never uses its value, so it is a warning, whatever the value is, unless the call returns nothing. The hint suits the value's type: a result or a reply says to check `.ok`, an error says to check it against `nil`, a multi-value call writes the destructuring, and any other value says to use it. Every hint offers `_ = …`, which drops the value on purpose and silences the warning.
- A call that returns nothing, such as `delete_key` or a proc with no `-> T`, never warns. A withable alone is §4.12's error instead.

<!-- validate: steps -->
```afkd
cache := { stale: "v1", fresh: "v2 — 新" }
delete_key(cache, "stale")
_ = $ make lint
r := sh("cargo test --workspace", timeout=30m)
if !r.ok { fail("tests: #{r.error}") }
_ = reviewer <- "Review the diff in #{run.scratch_dir}"
```

Without its `_ =`, the last line is the warning:

```text
daemon.afkd:9:5: warning: the claude.Reply that reviewer <- … returns is never used
    reviewer <- "Review the diff in #{run.scratch_dir}"
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := reviewer <- … then if !r.ok { fail(r.error) }, or drop it with _ = reviewer <- …
```

**Errors**

- `an expression statement must be a call or a send`. Hint: `assign it to a local with :=, or remove it`.
- Warning: `the <type> that <callee> returns is never used`. Hint: `check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)` for a result or reply, `check it, as in err := fs.make_dir(…) then if err != nil { fail(err.message) }, or drop it with _ = fs.make_dir(…)` for an error, and `use it, as in a condition or an assignment, or drop it with _ = len(…)` for anything else.
- Warning: `the 2 values that git.is_merged returns are never used`. Hint: `use them: merged, err := git.is_merged(…), or drop them with _ = git.is_merged(…)`.

### 4.3 Locals

```text
local  = identifier ':=' value
       | identifier ':' type '=' value
       | name { ',' name } ':=' expr
name   = identifier | '_'
value  = expr | shell_value                                (§4.10)
```

- `name := value` declares a local, typed by its value (§2.11). `name: T = value` declares one of type `T`, which the value must fit; `T` may be a `T?`, so `hint: string? = nil` is a local where `hint := nil` is an error. Either may take a `$` command as its value (§4.10).
- `name: T` with no value is an error: a local needs a value. Only a plain name takes a type, so there is no typed destructuring.
- Inside braces, `name :` on a line that reaches an `=` outside brackets is a typed local, so the braces are a block: `if ok { r: claude.Reply = critic <- task }`.
- A local's name is new in its proc or slot: not declared earlier in the same block or an enclosing one, not a parameter, a loop variable, a declaration in scope or a top-level name of the package, and not a name the file imports.
- `a, b := f()` takes a multi-value call apart, one new local per value, in order. There are exactly as many names as values. `_` drops its value and declares nothing, and a destructuring of only `_` is an error: write `_ = f()`.

<!-- validate: steps -->
```afkd
verdict := "pending — 保留"
attempts: int = 0
reply: claude.Reply = critic <- "Is the plan sound? Answer yes or no."
plan, err := fs.read_file("#{run.scratch_dir}/plan.md")
readme, _ := fs.read_file("README.md")
if err != nil { fail(err.message) }
$ echo #{verdict} #{attempts} #{reply.ok} #{len(plan)} #{len(readme)}
```

**Errors**

- `"<name>" is already declared in this block`, with a note at the first. Hint: ``use `=` to reassign``.
- `"<name>" is already declared`, for a name an enclosing block, a parameter, a loop or the package already holds, with a note saying which. Hint: `a local cannot reuse a name from an enclosing block or the package; pick another name`.
- `<n> names, but <call> gives <m> values`. Hint: `give one name per value; _ drops one`.
- `` `:=` declares a plain name ``, for `m.k := v` or `m.k, b := …`. Hint: ``assign into a field or index with `=` ``.
- `` expected `=` and the local's value, found a line break `` (§2.11).
- `nil has no type of its own` (§2.6), and `fail never returns, so it has no value to bind` (§4.9).

### 4.4 Assignment

```text
assignment = place ( '=' | '+=' | '-=' ) value
           | place { ',' place } '=' expr
place      = identifier | '_' | place '.' identifier | place '[' expr ']'
```

- `name = value` assigns an existing local or parameter. The value has the place's type.
- `m["k"] = v`, `m[key] = v`, `xs[i] = v` and `s.field = v` assign into a local's or a parameter's collection or struct (§2.12).
- `+=` and `-=` work on `int`, `float` and `duration`. `+=` also appends a list to a list, `xs += [ item ]`, and a string to a string, `label += " ✓"`.
- `m[k] += v` fails the run when `m` has no key `k`: write `m[k] = (m[k] ?? 0) + v`. A list index past the end fails the run too.
- `x = nil` empties a `T?`, and ends any narrowing of `x` (§2.6).
- `a, b = f()` assigns a multi-value call's values in order. Each target is a place, or `_`, which drops its value. The count rules of §4.3 hold.
- `_ = expr` evaluates `expr` and drops its value, every value of a multi-value call included. It silences §4.2's warning.
- Constants, definitions, loop variables and the names of other packages are never assigned.

<!-- validate: steps -->
```afkd
attempts := 0
attempts += 1
label := "build"
label += " ✓"
pause := 30s
pause -= 10s
sites := [ "blog" ]
sites += [ "web-ui" ]
sites[0] = "docs"
ports := { web: 8788 }
ports["api"] = 8789
ports["web"] += 1
merged := false
merged, _ = git.is_merged("HEAD", into="origin/master")
hint: string? = "retry later — 後で"
hint = nil
$ echo #{attempts} #{label} #{pause} #{len(sites)} #{merged} #{hint ?? "none"}
```

**Errors**

- `"<name>" is not declared`. Hint: ``declare it with `:=`: write `label := "日本"` ``, the statement written as a declaration.
- `cannot assign to constant "<name>"`. Hint: `constants are immutable; copy it into a local with :=`.
- `cannot assign to agent "builder"`, and the same for any definition. Hint: `definitions are fixed at load`.
- `cannot assign to loop variable "<name>"`. Hint: `copy it into a local with :=`.
- `cannot assign to a name of package "shared"`, and of a plugin, a std package or the prelude. Hint: `declare a local with := and assign to that`.
- `expected string, found int`, for a value of another type, with a note at the declaration. Hint: `write "3"`, or `interpolate it: "#{n}"`.
- `-= needs an int, float or duration, found string`. Hint: `use = to replace the value`.
- `` expected `:=` or `=` after the names, found `+=` ``. Hint: ``declare the names with `:=`, or assign them with `=` ``.
- `cannot assign to this expression` (§2.12), and `fields of <type> are read-only` (§2.8).
- Fails the run with `no key "<key>"` for `+=` or `-=` on a missing key, and with `index <i> is out of range for a list of <n> items`.

### 4.5 `if`

```text
if_stmt = 'if' expr block [ 'else' ( if_stmt | block ) ]
```

- The condition is a `bool` (§3.4). Braces are required, and parentheses around the condition are not.
- `else` and `else if` follow the closing `}` on the same line.
- A check against `nil` narrows a `T?` local or parameter where the check holds (§2.6).
- When every branch of an `if … else` ends its path, with `return`, `break` or `fail(…)`, code after it never runs, which is a warning.

<!-- validate: decl -->
```afkd
Verdict :: enum { approved, rejected, blocked }

settle :: proc(verdict: Verdict, hint: string?) {
  if verdict == .blocked {
    fail("card unimplementable as written — see the card's comment")
  } else if verdict == .rejected {
    fail("plan not approved within retries")
  } else {
    $ echo approved
  }
  if hint == nil {
    return
  }
  $ echo #{hint}
}
```

**Errors**

- `` expected `{`, found `<token>` ``, for a condition with no braced block after it.
- `` `else` must follow `}` on the same line ``. Hint: ``write `} else {` ``, or ``write `} else if … {` ``.
- `` `else` without `if` ``. Hint: ``` `else` follows an `if` block's `}` on the same line ```.
- Warning: `code after if/else never runs`, with the note `each branch of this if/else returns, breaks or fails`.

### 4.6 `for`

```text
for_stmt = 'for' name [ ',' name ] 'in' ( expr | expr '..<' expr ) block
```

| Form | Binds |
| --- | --- |
| `for v in list` | each item |
| `for i, v in list` | the index from 0, and the item |
| `for v in map` | each value |
| `for k, v in map` | the key, and the value |
| `for k, _ in map` | the key only |
| `for i in a..<b` | the ints from `a` up to `b - 1` |
| `for _ in 0..<3` | nothing; the body runs 3 times |

- One name binds the value. A second name puts the key or the index in front of it.
- `..<` is the only range, and it excludes its end. A range with `b <= a` runs zero times. Its bounds are ints.
- A map is walked in byte-wise key order.
- The collection, or the range's bounds, is evaluated once, before the first iteration.
- Loop variables are new in each iteration and cannot be assigned.
- Every loop is bounded: there is no `while` and no condition-only `for`. Poll with `for _ in 0..<n { … time.sleep(…) }`.
- A `for` runs only inside a proc or a slot.

<!-- validate: steps -->
```afkd
sites := { blog: "/srv/blog", "web-ui": "/srv/web ui", "日本": "/srv/日本" }
for name, dir in sites {
  $ echo #{name} #{dir}
}
for i, check in [ "cargo fmt --check", "cargo test --workspace" ] {
  $ echo #{i} #{check}
}
for attempt in 1..<4 {
  $ echo attempt #{attempt} of 3
}
```

The sites print in the order `blog`, `web-ui`, `日本`.

**Errors**

- ``a `for` binds one or two names``. Hint: ``` `for v in xs` binds each item; `for i, v in xs` puts the index or key first ```.
- `cannot iterate an int`. Hint: `a for iterates a list, a map or a range such as 0..<n`.
- `a range binds one name`. Hint: `bind one name: for i in …`.
- `expected int, found string`, for a range bound. Hint: `write 3 without quotes`.
- `"<name>" is already declared`, for `for key, key in …`. Hint: `rename one`.
- `cannot assign to loop variable "<name>"` (§4.4), and `cannot iterate a list[string]?, which may be nil` (§2.6).
- ``a `for` runs only inside a proc or a slot``, at the top level. Hint: `write each definition out, and put the part they repeat in a proc they call`.
- `` `while` is not a keyword `` (§1.6), and `` `..` is not an operator `` (§1.7).

### 4.7 `break`

- `break` leaves the innermost `for`.
- It never leaves a `parallel` branch (§4.11).
- Code after a `break` in the same block never runs, which is a warning.

<!-- validate: steps -->
```afkd
for attempt in 0..<5 {
  if sh("curl -fsS https://afkd.sh/").ok {
    break
  }
  $ echo attempt #{attempt} failed — retrying
  time.sleep(30s)
}
```

**Errors**

- `break outside a for`. Hint: `remove it: break ends the innermost for`.
- `break cannot leave a parallel branch`. Hint: `a branch ends at the end of its block; skip the rest with if`.
- Warning: `code after break never runs`, with the note `break leaves the loop here`.

### 4.8 `return`

```text
return_stmt = 'return' [ value { ',' expr } ]
```

- In a proc that declares `-> T`, `return value` ends the proc with a value of type `T`, and every path through the body ends in a `return` or a `fail(…)` statement. A `for` loop never counts as ending a path, since it may run zero times; a `with` block that ends its path does.
- In a proc that declares `-> (A, B)`, `return a, b` gives exactly that many values, in order, each of its type. A multi-value call's values are not spread: `return f()` gives one value.
- In a proc without `-> T`, `return` alone ends the proc early.
- In a slot, `return` alone ends the slot early, with success. A slot returns no value.
- The value may be a `$` command, `return $ cargo test` (§4.10).
- Code after a `return` in the same block never runs, which is a warning.

<!-- validate: decl -->
```afkd
Decision :: enum { go, stop }

decide :: proc(ok: bool) -> Decision {
  if ok {
    return .go
  }
  return .stop
}

split :: proc(line: string) -> (string, string) {
  return line, "日本 ✓"
}

version :: proc() -> string {
  with git.worktree("origin/master") {
    text, err := fs.read_file("VERSION")
    if err != nil { fail("no VERSION: #{err.message}") }
    return text
  }
}
```

**Errors**

- `proc "<name>" can reach its end without returning <type>`, at the body's closing brace. Hint: `end every path with return or fail(…)`.
- `return gives 1 value, but proc "<name>" returns 2`. Hint: `give one value per return type, comma-separated: (string, int)`.
- `return needs 2 values: (string, int)`, for a bare `return`. Hint: `return them comma-separated: return …, …`.
- `proc "<name>" declares no return type, so return takes no value`. Hint: `declare one with -> T after the parameters`, or, for several values, `declare them with -> (A, B) after the parameters`.
- `a slot returns no value`. Hint: ``a slot returns nothing: write `return` alone, keep the value in a local, or `fail(reason)` ``.
- `expected string, found int`, for a value of another type, with the note `<proc> returns string`.
- `return cannot leave a parallel branch`. Hint: `return after the parallel`.
- Warning: `code after return never runs`, with the note `return ends the proc here`, or `the slot`.

### 4.9 `fail`

`fail(reason)` ends the run with a fault carrying `reason`, any `string` expression. `fail()` uses the reason `failed`.

- `fail` is a prelude function, `fail(reason: string = "failed")`, but it never returns, and the checker knows it. A `fail(…)` statement ends a path as `return` does (§4.8), and the rest of a block after `if x == nil { fail(…) }` sees `x` narrowed (§2.6).
- Its type is `never`, the type of an expression that never gives a value, and `never` fits every type. So `fail(…)` stands wherever a value is expected: an argument, a list or map item, a side of an operator, a condition, a `return` value, an interpolation, a typed local's value, and the fallback of `??` (§3.5). Where it meets another type the result is that type, so `m[k] ?? fail("missing")` is a plain `T`.
- It runs only when it is reached: `??` evaluates its right side only on `nil`, and `&&` and `||` short-circuit. Only a `fail(…)` statement ends a path; one inside an expression does not.
- Nothing gives `fail(…)` a type to bind, so `x := fail()`, `a, b := fail()` and `_ = fail()` are errors.
- `never` is a name for the docs and the diagnostics only. No proc declares `-> never`, and a written `never` is an unknown type.
- A fault runs every enclosing `with` scope's teardown (§4.12), cancels the other branches of a `parallel` (§4.11), and ends the run faulted. A proc's caller cannot catch it.
- Code after a `fail(…)` statement in the same block never runs, which is a warning.

<!-- validate: decl -->
```afkd
prompt :: proc(name: string) -> string {
  text, err := fs.read_file("prompts/#{name}")
  if err != nil { fail("cannot read #{err.path}: #{err.message}") }
  return text
}

pick_branch :: proc(state: map[string], approved: bool) -> string {
  if !approved { fail() }
  return state["branch"] ?? fail("no branch in the state — 状態にブランチなし")
}
```

**Errors**

- `` `fail` is a call, not a keyword ``, for `fail "reason"` or a bare `fail`. Hint: `write fail("reason")`, or `write fail()`.
- `fail never returns, so it has no value to bind`. Hint: `call it on a line of its own: fail()`, with its argument.
- `unknown type "never"` (§2.1).
- Warning: `code after fail(…) never runs`, with the note `fail(…) ends the run here`.
- Fails the run with the reason, or with `failed`.

### 4.10 Shell lines

```text
shell_line  = '$' command
shell_value = '$' command        (the whole right side of ':=', '=' or 'return')
command     = raw text to the end of the line, continued past a trailing '\'
```

A line that starts with `$` runs the rest of the line as a shell command. It is the everyday way to run one.

- **As a statement.** A `$` line on its own yields nothing and takes no options. A non-zero exit, a kill by a signal, or its timeout fails the run: it is the one statement that fails the run on its command's failure (§4.13). It is bounded by `sh`'s default timeout, 10 minutes.
- **As a value.** After `:=`, `=` (`_ =` included) or `return`, a `$` command is the whole right side, and its value is the `core.Process_Result` that `sh` returns (§2.8). It runs as `sh` does by default: stdout and stderr are captured, the output still reaches the run's log, and it is stopped after 10 minutes. Its failure does not fail the run, as no call's does.
- **Nowhere else.** A `$` anywhere else is an error at the `$`: in a condition, in an argument, after `+=` or `-=`, or in a statement that does not start its line, as in `a := 1; b := $ ls` or `if ok { r := $ make }`.
- **The raw rest of the line.** Everything after `$ ` to the end of the line goes to `/bin/sh -c` as written, with no quotes and no escapes. `//`, `/*`, `;`, `#` and `}` there are the shell's, so a `$` command always ends its line, and no code can follow it on that line.
- **Quoted interpolation.** `#{x}` on a `$` line inserts its value shell-quoted, as exactly one argument, whatever it holds: spaces, a `;`, quotes, line breaks, nothing at all. Shell syntax the command needs, such as globs, pipes and `$VAR`, goes in the line's own text.
- **Continuation.** A `$` line that ends in `\` continues on the next line, and the `\` and the line break reach the shell as they are. It is still one command in one shell, so a `cd` holds for its continued lines but not for the next `$` line.
- **`sh` for the rest.** A timeout, `detached`, a per-call `cwd` or `env`, `capture`, and a script over several lines are `sh(…)`'s (chapter 14). A command built from data takes its arguments as a list, `sh([ "rm", path ])`, in which each item is exactly one argument. `sh` does not quote: `sh("rm #{path}")` inserts `path` as shell text.
- **`afkd fmt`** writes an `sh("…")` call as a `$` value wherever the two run the same command: the call is the whole right side of `:=`, `=` or a one-value `return`, and its one argument is a plain, one-line string with no `#{…}`. `r := sh("cargo test --workspace")` becomes `r := $ cargo test --workspace`. A bare `sh("…")` statement stays as written, since a `$` line would fail the run where the call does not.

```afkd
import "core"
import "core:manual"

ship :: proc(name: string) -> core.Process_Result {
  status := $ git status --porcelain
  if status.stdout != "" {
    fail("dirty tree:\n#{status.stdout}")
  }
  _ = $ docker stop #{name}
  return $ cargo test --workspace
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    path := "builds/café menu; v2"
    $ rm -f #{path} $AFKD_SCRATCH_DIR/*.ok
    $ cd web && \
      pnpm install --frozen-lockfile && \
      pnpm build
    r := ship("web — ウェブ")
    if !r.ok { fail("tests: #{r.error}") }
    migrated := sh([ "./migrate.sh", path ], timeout=1h)
    if !migrated.ok { fail("migrate: #{migrated.error}") }
  }
}
```

`rm` gets `builds/café menu; v2` as one argument, and the shell expands `$AFKD_SCRATCH_DIR/*.ok`.

**Errors**

- `` a `$` command must start its line or follow `:=`, `=` or `return` ``, at the `$`. Hint: ``the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)` ``.
- `` a `$` line needs a command ``. Hint: ``write the command after `$`, as in `$ make test` ``.
- `` expected an expression, found a `$` line ``, in a struct or schema field's default or a call's argument. Hint: ``the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)` ``. At the top level of a file it is `` expected a declaration, found a `$` line ``.
- `2 names, but $ ls gives 1 value`. Hint: `give one name per value; _ drops one`.
- `expected string, found core.Process_Result`, for a `$` value where another type goes.
- Fails the run with `command failed: <command> (<why>)`: `(exit status 2)`, `(killed by a signal)`, `(timed out after 10m)`.

### 4.11 `parallel`

```text
parallel_stmt = 'parallel' [ '(' 'max' '=' expr ')' ] ( block | for_stmt )
```

- `parallel { … }` runs each statement directly in its block as a branch. A bare block is one branch.
- `parallel for …` runs each iteration as a branch.
- `parallel(max=N)` runs at most `N` branches at once, `N >= 1`, starting them in written or iteration order. Without `max`, every branch starts at once.
- The statement ends when every branch has. A branch fails only when something in it faults (§4.13): a `$` line, a `fail(…)`, a failed proc or a run-time fault. A call whose failed value it drops does not fail it.
- The first branch to fail cancels the rest, and the statement fails, which fails the run. Running commands get SIGTERM, then SIGKILL after 10 seconds, and agents are stopped.
- A branch reads the outer locals as they were when it started. It never assigns one; a local it declares with `:=` is its own.
- `return` and `break` never leave a branch.
- `parallel` is a statement only, and gives no value.

<!-- validate: steps -->
```afkd
parallel {
  $ cargo clippy -- -D warnings
  {
    $ pnpm install --frozen-lockfile
    $ pnpm build
  }
}
sites := [ "blog", "web-ui", "日本語サイト" ]
parallel(max=2) for site in sites {
  r := sh([ "./deploy.sh", site ], timeout=15m)
  if !r.ok { fail("#{site}: #{r.error}") }
}
```

**Errors**

- `` `parallel` takes only `max=N` ``. Hint: ``` `parallel(max=2) { ... }` runs at most two branches at once ```.
- `max must be at least 1, not 0`. Hint: `give max 1 or more, or drop it to start every branch at once`. A `max` known only at run time fails the run with the same message, before any branch starts.
- `a parallel branch cannot assign <name>, declared outside it`, with a note at the declaration. Hint: `declare a local in the branch with :=, or assign after the parallel`.
- `return cannot leave a parallel branch` and `break cannot leave a parallel branch` (§4.7, §4.8).

### 4.12 `with`

```text
with_stmt = 'with' expr block
```

`with` runs a block inside a scope: its setup runs before the block, and its teardown after it, always.

- `with` takes exactly one expression of type `core.Scope`, then a block. A `core.Scope` comes only from a withable, and is valid only directly after `with`: a withable as a statement, assigned or passed is an error.
- The withables are the prelude's `sandbox(s)`, which confines the block to a sandbox; `git.worktree(rev)`, which cuts a throwaway worktree from `rev`, moves the current directory into it, and removes it and its branch at teardown; `env.vars(vars)`, which overlays environment variables for child processes; and the withables a plugin declares. Their parameters are chapter 14's.
- Teardown runs when the block ends for any reason: success, `return`, `break`, `fail(…)`, a failure of the run, a timeout or a stop.
- Scopes nest, and an inner scope sees the outer ones: sandboxes meet, env overlays stack with the inner value winning, and the current directory moves into a worktree.
- Everything called inside the block runs in the scope, procs and agent sends included.
- When every slot of a service is wrapped whole in the same `with sandbox(…)` or `with env.vars(…)`, it is an error: the service's own `sandbox` or `env` setting does that (chapter 10). Wrapping only some slots stays legal.

```afkd
import "core"
import "core:env"
import "core:git"
import "core:manual"

repo_jail :: sandbox {
  read_write "/srv/app"
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    with git.worktree("origin/master") {
      $ cargo build --release
      with sandbox(repo_jail) {
        with env.vars({ DEPLOY_ENV: "staging", REGION: "東京" }) {
          r := sh("./deploy.sh", timeout=15m)
          if !r.ok { fail("deploy: #{r.error}") }
        }
      }
    }
  }
}
```

**Errors**

- `with takes a core.Scope, found <type>`. Hint: `with enters a scope, such as sandbox(…), git.worktree(…) or env.vars(…)`.
- `a core.Scope is valid only directly after with`. Hint: `enter it: with git.worktree("origin/master") { … }`.
- `` expected `{`, found `,` ``, for two scopes after one `with`: nest them instead.
- `expected core.Sandbox, found string`, and the like, for a withable's argument of the wrong type.
- `every slot of service "<name>" runs inside the same sandbox(<sandbox>)`. Hint: `use the service's sandbox setting, which applies the sandbox to every slot`. For `env.vars(…)` the hint is `use the service's env setting, which applies the env overlay to every slot`.

### 4.13 Failure rules

**No call fails the run by itself.** A call that can fail returns its failure as a value, wherever the call stands: a `core.Process_Result` (`sh`, `git.fetch`, a `$` value), its package's error `E?` (§2.9), or a reply (`<-`). A proc that returns one of these is a call like any other. The run goes on, and the caller decides what a failure means:

| Use | On failure |
| --- | --- |
| Read: `if sh("cargo test").ok { … }`, `if fs.make_dir(p) != nil { … }` | `.ok` is `false`, or the error is not `nil`; the run goes on |
| Assigned: `r := sh("cargo test")`, `r := $ cargo test`, `err := fs.make_dir(p)` | read `r.ok`, `r.code` and `r.error`, or `err.message` once `err != nil` |
| Dropped: `_ = $ make lint`, `_ = daemon.stop(develop)` | the value and its failure are dropped |
| Passed, returned or stored: `report(sh("cargo test"))`, `return $ cargo test`, `[ sh("make") ]` | the receiver decides |
| On its own: `sh("make lint")`, `builder <- task`, `daemon.stop(develop)` | the value and its failure are dropped, and the load warns (§4.2) |

**What fails the run:**

- a `$` line on its own (§4.10) that exits non-zero, is killed by a signal, or times out;
- `fail(…)` (§4.9);
- a proc whose body failed: a proc's failure reaches its caller, which cannot catch it;
- the run-time faults: an index out of range, `+=` or `-=` on a missing map key, a division by zero, an integer, float or duration overflow, `int(x)` of a float outside the int range, an `sh` list that is empty when it runs, and a `parallel` `max` below 1.

A timed-out call is a failed result like any other: only a `$` line on its own turns it into a failed run. A missing key read is `nil`, not a failure.

**Calls that return a value and an error.** `fs.read_file` gives its text and an `fs.Error?`, `git.is_merged` its answer and a `git.Error?`, and `strconv.parse_int` and `strconv.parse_float` the number and a `strconv.Error?`. Destructure the call and read the error, or drop the error with `_`. None has a one-value form: where one value is expected, the call is §3.7's multi-value error. `??` and `== nil` read absence, not a failure, so on such a call each is an error whose hint destructures it.

<!-- validate: steps -->
```afkd
r := sh("make lint", timeout=20m)
if !r.ok { fail("lint: #{r.error}") }
err := fs.make_dir("cache/日本", parents=true)
if err != nil { fail(err.message) }
reply := builder <- "Implement task.md — 実装して"
if !reply.ok { fail("builder: #{reply.error}") }
merged, git_err := git.is_merged("HEAD", into="origin/master")
if git_err != nil { fail("cannot tell: #{git_err.message}") }
_ = daemon.stop(develop, timeout=2h)
if !merged { fail("the push did not land") }
```

**Errors**

- `?? cannot read the error <callee> returns` (§3.5).
- `== nil cannot read the error git.is_merged returns`, and `!= nil`. Hint: `destructure it and test the error, nil when the call worked: _, err := git.is_merged(…), then if err != nil { … }`.
- `<callee> returns 2 values, where one value is expected` (§3.7).
- Fails the run: `index 5 is out of range for a list of 2 items`, `no key "gone"`, `division by zero`, `integer overflow`, `float overflow`, `duration overflow`, `int: <x> is outside the 64-bit integer range`, `sh's command list is empty`, and `max must be at least 1, not 0`.
