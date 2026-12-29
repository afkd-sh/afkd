# Language reference

afk is a hybrid scripting language of declarations and procs. This reference specifies the afk language 1 construct by construct: its grammar, meaning and load errors.

The reference is normative: it describes the language exactly as afkd builds and checks it today. The [language overview](overview.md) tours the same language by example, and the [language guide](guide.md) teaches it task by task. The [design record](../lang-design.md) is the specification the language was built from, and it keeps the history, alternatives and decisions that this page leaves out.

## Notation

**Grammar** is written in `text` blocks:

- `'x'` is a literal token, and a bare word names a rule.
- `[ a ]` is optional, `{ a }` repeats zero or more times, `a | b` is a choice, and `( … )` groups.
- Each block lists only the rules its section is about. The rules it uses from elsewhere are defined once: the literals in §1.7 and §1.8, `type` and `qualified_name` in §2.1, `expr` in §3.1, and `block` in §4.1.

**Errors** are the diagnostics a construct can produce:

- An **error** is a load error. `afk validate` reports it, and the daemon refuses to load the config. Every error names the file, line and column, underlines the code at fault, and most carry a `hint:` line that writes the fix.
- A **warning** is an `afk lint` finding, under its rule's name (§16.4). No load prints it: it never stops a load, and `afk validate` passes a config that has one.
- **Fails the run** means a fault at run time: the run stops, and the run's log names the reason.

A message is quoted as afkd prints it. Angle brackets stand for the name, type or value it names: `` cannot apply + to <type> and <type> ``. Each section lists the errors its construct produces. An error that several constructs share is listed once, where it belongs, and the other sections point there.

**Examples.** Every ` ```afk ` block on this page loads, so a reader can copy and edit any of them. A block of statements loads as the body of a service's `on_run` slot, and a block of declarations as a file of its own; both get the std imports, and the agents, jails, queues and services they name, from the file around them. Code that does not load, such as an error case, is a `text` block with afkd's diagnostic under it:

```text
daemon.afk:2:6: error: a condition is a bool, found int
  if retries {}
     ^^^^^^^
  hint: compare it: retries > 0
```

**Section numbers** such as §2.6 refer to this page.

## Contents

**Part 1: the core language**

1. [Lexical structure](#1-lexical-structure): [source files](#11-source-files), [comments](#12-comments), [statements and separators](#13-statements-and-separators), [identifiers](#14-identifiers), [naming conventions](#15-naming-conventions), [reserved words](#16-reserved-words), [literals](#17-literals), [strings](#18-strings)
2. [Types](#2-types): [the types](#21-the-types), [primitive types](#22-primitive-types), [lists and maps](#23-lists-and-maps), [enums](#24-enums), [structs](#25-structs), [optional types and nil](#26-optional-types-and-nil), [proc types](#27-proc-types), [runtime and agent types](#28-runtime-and-agent-types), [error types](#29-error-types), [plugin handle types](#210-plugin-handle-types), [inference and annotation](#211-inference-and-annotation), [value semantics](#212-value-semantics), [results](#213-results), [aliases](#214-aliases)
3. [Expressions](#3-expressions): [precedence](#31-precedence), [arithmetic and joining](#32-arithmetic-and-joining), [comparison](#33-comparison), [conditions and logical operators](#34-conditions-and-logical-operators), [fallback](#35-fallback), [field access and indexing](#36-field-access-and-indexing), [calls](#37-calls), [pipes](#38-pipes)
4. [Statements](#4-statements): [blocks](#41-blocks), [expression statements](#42-expression-statements), [locals](#43-locals), [assignment](#44-assignment), [`if`](#45-if), [`for`](#46-for), [`break` and `continue`](#47-break-and-continue), [`return`](#48-return), [`fail`](#49-fail), [shell lines](#410-shell-lines), [`parallel`](#411-parallel), [`with`](#412-with), [failure rules](#413-failure-rules), [`match`](#414-match)

**Part 2: declarations and definitions**

5. [Declarations and constants](#5-declarations-and-constants): [declarations](#51-declarations), [constants](#52-constants), [settings bodies](#53-settings-bodies), [local definitions](#54-local-definitions)
6. [Procs](#6-procs): [declaring a proc](#61-declaring-a-proc), [parameters](#62-parameters), [calling a proc](#63-calling-a-proc), [procs as values](#64-procs-as-values), [context and tracing](#65-context-and-tracing), [`fn.partial`](#66-fnpartial), [type parameters](#67-type-parameters)
7. [Agents and replies](#7-agents-and-replies): [making an agent](#71-making-an-agent), [agent settings](#72-agent-settings), [calling an agent](#73-calling-an-agent), [results and spend](#74-results-and-spend), [sessions](#75-sessions), [procs as tools](#76-procs-as-tools)
8. [Jails](#8-jails): [declaring a jail](#81-declaring-a-jail), [applying a jail](#82-applying-a-jail), [the built-in jail unconfined](#83-the-built-in-jail-unconfined)
9. [Queues](#9-queues): [declaring a queue](#91-declaring-a-queue), [joining a queue](#92-joining-a-queue), [capacity at run time](#93-capacity-at-run-time), [a block on a lane](#94-a-block-on-a-lane)
10. [Services](#10-services): [declaring a service](#101-declaring-a-service), [service settings](#102-service-settings), [slots](#103-slots), [lifecycle](#104-lifecycle), [kept runs](#105-kept-runs), [instances](#106-instances), [`self` and service values](#107-self-and-service-values)
11. [Triggers](#11-triggers): [trigger kinds](#111-trigger-kinds), [`interval`](#112-interval), [`daily`](#113-daily), [`hourly`](#114-hourly), [`monthly`](#115-monthly), [`fswatch`](#116-fswatch), [`webhook`](#117-webhook), [`manual`](#118-manual), [plugin trigger kinds](#119-plugin-trigger-kinds)

**Part 3: programs and the runtime**

12. [Packages and imports](#12-packages-and-imports): [packages](#121-packages), [the entry file and package main](#122-the-entry-file-and-package-main), [what loads](#123-what-loads), [`import`](#124-import), [std imports](#125-std-imports), [name resolution](#126-name-resolution), [qualified identity](#127-qualified-identity)
13. [Plugins](#13-plugins): [importing a plugin](#131-importing-a-plugin), [leaves and `as`](#132-leaves-and-as), [what a plugin provides](#133-what-a-plugin-provides), [kinds](#134-kinds), [actions](#135-actions), [values](#136-values), [handle types](#137-handle-types), [withables](#138-withables), [plugin config files](#139-plugin-config-files), [conf packs](#1310-conf-packs)
14. [Standard library](#14-standard-library): [the std packages](#141-the-std-packages), [prelude](#142-prelude), [`fs`](#143-fs), [`git`](#144-git), [`env`](#145-env), [`afkd`: services](#146-afkd-services), [`afkd`: reload, quit and capacity](#147-afkd-reload-quit-and-capacity), [`time`](#148-time), [`int`, `float` and `bool`](#149-int-float-and-bool), [`json`](#1410-json), [`io`](#1411-io), [`os`](#1412-os), [checksums](#1413-checksums), [`re`](#1414-re), [`math`](#1415-math), [`csv`](#1416-csv), [`net`](#1417-net), [`path`](#1418-path), [`str`](#1419-str), [`rnd`](#1420-rnd), [`fn`](#1421-fn), [trigger packages](#1422-trigger-packages), [agent packages](#1423-agent-packages), [`list`](#1424-list), [`map`](#1425-map), [`result`](#1426-result), [`duration`](#1427-duration)
15. [Daemon configuration](#15-daemon-configuration): [the `daemon` block](#151-the-daemon-block)
16. [Load-time validation](#16-load-time-validation): [when it runs](#161-when-it-runs), [the diagnostic shape](#162-the-diagnostic-shape), [errors by area](#163-errors-by-area), [warnings](#164-warnings), [the catalogue](#165-the-catalogue)
17. [Runtime](#17-runtime): [when things are evaluated](#171-when-things-are-evaluated), [run data](#172-run-data), [the current directory](#173-the-current-directory), [the child environment](#174-the-child-environment), [locals and state](#175-locals-and-state), [stops, timeouts and teardown](#176-stops-timeouts-and-teardown), [the run tree](#177-the-run-tree)
18. [Scripts](#18-scripts): [what a script is](#181-what-a-script-is), [`main`](#182-main), [the run](#183-the-run), [daemon calls](#184-daemon-calls)
19. [Tests](#19-tests): [the test block](#191-the-test-block), [test files](#192-test-files), [what a test may do](#193-what-a-test-may-do), [running tests](#194-running-tests)

## 1. Lexical structure

### 1.1 Source files

A config is a tree of `.afk` files rooted at one entry file, `daemon.afk`. How the files of a tree join into packages is chapter 12.

- A file is UTF-8 text with the extension `.afk`.
- A file is at most 4 MiB.
- Brackets, blocks, bodies, operator chains and `#{…}` interpolations nest at most 256 deep. A constant's value nests at most 256 deep too, and its other limits are §5.2's.
- No file names its package: the directory it sits in does. A `package` line is an error wherever it stands, and the rest of the file is read as if the line were gone.
- A `#!` line is allowed as the very first line of a file, and is ignored, so `#!/usr/bin/env afk` works.
- A plugin's config file is written in the same language, but holds settings only: no imports and no declarations (§13.9).

```afk
#!/usr/bin/env afk
// ~/.config/afkd/daemon.afk: the entry file of package main.
import "svc:manual"

greet :: service(manual) {
  on_run proc(run) {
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
  daemon.afk:1:1: error: a file's package is its directory; delete this line
  package main // the entry
  ^^^^^^^^^^^^
    hint: without it, the file goes on with `import "shared"` (daemon.afk:2)
  ```

- `` `#!` is only allowed as the first line of a file ``, at a `#!` past line 1. Hint: ``delete it; only line 1 may start with `#!` ``.

### 1.2 Comments

```text
line_comment  = '//' { any character but a line break }
doc_comment   = '///' { any character but a line break }
block_comment = '/*' { block_comment | any character } '*/'
```

- `//` starts a comment that runs to the end of the line.
- `/* … */` is a block comment. Block comments nest, so commenting out code that already holds one works.
- Neither is a comment inside a string, or on the part of a `$` line that belongs to the shell (§4.10). There, `//` and `/*` are the text the shell gets.
- `#` does not start a comment. It appears only in `#{…}` interpolation (§1.8), in a first-line `#!` (§1.1), and as shell text on a `$` line.
- `///` lines directly above any declaration are its description: a constant, a struct, an enum, a type alias, a queue, a jail, an agent, a service or a proc, top-level or local (§5.4). So are those above a struct field and an enum's member. A typed reply's JSON schema carries a struct's, an enum's, a field's and a member's description (§7.4), and an alias's wherever the alias is written (§2.14). Each line is its comment without the `///`, one space after it and its trailing blanks, and the lines are joined with line breaks. The description is the last run of `///` lines, with no blank line inside it or between it and the declaration, so a `//` comment, a block comment or a blank line after the `///` lines leaves none. A description changes nothing but the schema, and `afk fmt` keeps every `///` line where it stands.
- `afk doc` shows a declaration's description: the first line of it under the declaration's signature when it lists a package's names, all of it when it shows one name (§14.1).
- `///` lines directly above a proc, top-level or local, are read the same way and take one fixed plain-text form, in this order. The **summary** is one or more lines, up to the first blank `///` line, and is the proc's description. After a blank `///` line a line `Parameters:` opens the block of **items**, one for each parameter, indented two spaces and written `name : text`, with no bullet and no backticks: an item that wraps goes on in lines indented deeper than two spaces, and the lines join to the item's text with single spaces. When the proc returns a value, a blank `///` line and a last paragraph that starts with the word `Returns` say what it gives back, as it is written. A proc with no parameters has no `Parameters:` block, and one that returns nothing or `!` has no `Returns` paragraph. Any spaces before an item's colon are fine, so `name: text` reads as `name : text` does, and colons may be lined up by hand. A paragraph that is none of these is plain text. The checker holds every proc's items to its signature, below, and the `proc-description` lint (§16.4) asks every described proc for each part that applies. An agent is handed a proc in its `tools` with its summary, its `Returns` paragraph and each item's text (§7.6). No line is a Javadoc tag: a word after an `@` is plain text, in a proc's description as in any other.
- A line in the block at exactly two spaces starts an item, so a wrapped line put there that itself starts with a word and a colon, such as `Default: 30 when nil.`, is an item of its own, and the checker reports `Default` as naming no parameter. Indented deeper it goes on with the item above it, colon and all.
- `///` lines at the very top of a file, before its first import or declaration and with a blank line after them, are the file's description. It is read as a declaration's is, and takes no block: a `Parameters:` line is text. A run of `///` lines opens the comments that lead the file's first import or declaration, with no blank line inside it, and the blank line comes before the next comment or before that import or declaration. Without that blank line the lines read as they do otherwise: above a declaration they are its description, above an import a plain comment. A `//` line right after them, or a `////` line, means no description. `afk fmt` keeps the block at the top with one blank line after it.
- A `////` line is a plain comment, and so is `///` above a statement, an import, a setting or the `daemon` block: it describes nothing, except the file's description above.

<!-- validate: decl -->
```afk
/// How many builds run at once — 同時実行数.
/// A second line of text here.
MAX_BUILDS :: 4
```

```afk
/// The nightly jobs of this config — 夜間ジョブ.
/// A second line of text here.

import "svc:daily"

nightly :: service(daily) {
  at "02:30"

  on_run proc(_run) {
    $ make nightly
  }
}
```

```afk
// The nightly build. A line comment runs to the end of the line.
import "std:int"
import "svc:daily"

/* A block comment spans lines,
   /* nests, */
   and ends here. */

BUILD :: 42
TAG   :: "build #{int.to_str(BUILD)} — ビルド" // `#` opens interpolation and nothing else

nightly :: service(daily) {
  at "02:30"

  on_run proc(_run) {
    $ echo #{TAG} # the shell's comment // still the shell's text
  }
}
```

<!-- validate: decl -->
```afk
/// Runs one make target and says whether it passed — 日本 ✓.
/// Mail from @local/inbox/triage is read the same way.
///
/// Parameters:
///   name : The make target, such as lint or test.
///   dir  : Where to run it,
///          relative to the work dir.
///
/// Returns whether it passed.
run_check :: proc(name: str, dir := ".") -> bool {
  match exec(["make", "-C", dir, name]) {
    Ok(_) => true
    Err(_) => false
  }
}
```

**Errors**

- `unterminated block comment`, at a `/*` that no `*/` closes. Hint: ``close it with `*/`; block comments nest, so every `/*` needs one``.
- `` `#` does not start a comment ``. Hint: ``use `//` ``.
- `"nmae" in the Parameters block names no parameter of run_check`, at the item's line, as each of these errors is, a `_` parameter taking no item. Hint: `did you mean "name"?`, else `its parameters are name and dir`, and for a proc without any, `run_check takes no parameters: drop the Parameters block`.
- `"name" has two items in the Parameters block of run_check`. Hint: `keep one`.
- `the item for x in the Parameters block of run_check has no text`. Hint: `write ///   x : <what it is>`.
- `an item of the Parameters block of run_check is a name, a colon and its text`, at a line of the block that is no item and goes on none: one indented one space, a two-space line with no name and colon, or a deeper line with no item above it. Hint: `write ///   name : <what it is>, or indent a wrapped line deeper than two spaces`.

### 1.3 Statements and separators

- A statement, a setting or a declaration ends at a line break, at `;`, or at the `}` that closes its block.
- Two statements, two settings or two declarations on one line are separated by `;`.
- Inside `( )`, `[ ]` and a map literal's `{}`, line breaks are not significant. An expression that has to span lines is wrapped in parentheses.
- A setting whose list value ends in `,` continues on the next line. Blank lines and comment lines in between are skipped, and the next item either ends the value or carries it on with another `,`.
- A line whose first token is `|>` continues the line before, past blank and comment lines, so a chain of calls broken before each `|>` is one expression (§3.8).
- A line that ends in a match arm's `=>` continues on the next line, which holds the arm's statement (§4.14).
- `\` continues a line only on a `$` line, where it belongs to the shell (§4.10).

`work_jail :: jail { network []; read_only [ "/srv" ] }` is two settings, and without the `;` it is an error. `afk fmt` puts `;`-separated items on lines of their own, so the examples on this page never show one.

```afk
import "std:int"
import "svc:fswatch"

CHECKS :: ["cargo fmt --check", "cargo clippy -- -D warnings"]

docs :: service(fswatch) {
  paths "docs/",
        // Watch README.md and the Japanese notes too.
        "README.md",
        "日本語/メモ.md"

  on_run proc(_run, changes) {
    if len(changes) > 20 { fail("too many changes at once: #{int.to_str(len(changes))}") }
    for check in CHECKS {
      match sh(check, timeout=20m) {
        Ok(_) => {}
        Err(r) => fail("#{check}: #{r.message}")
      }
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
- `_` alone is the discard. It stands as a `for` binding (§4.6), as a slot's parameter, as a name in a destructuring `:=` or `=` (§4.3, §4.4), and as the target of `_ = expr`. It is never read and never declared. In a type it stands only for the value of a result in a parameter's type, `res: result[_, fs.Error]` (§2.13).

<!-- validate: steps -->
```afk
owners := { blog: "ada", "web-ui": "グレース" }
for name, _ in owners {
  $ echo #{name}
}
notes := fs.read_file("notes/今日.md") |> ok ?? ""
_ = $ ./notify.sh #{notes}
```

**Errors**

- `` invalid identifier `<text>` ``. Hint: ``an identifier is ASCII letters, digits and `_` ``.
- `"<name>" and "<name>" differ only in case`, with a note at the earlier one. Hint: `names are case-sensitive but must not differ only in case; rename one`.
- `unknown name "<name>"`. Its hint names the nearest visible name and where it is declared, as in `did you mean "verdict" (daemon.afk:5)?`. The literals `true` and `false` are candidates too, so `treu` gets `did you mean "true"?`. A name that an installed plugin or a std package the file does not import would bind gets its import, as in `did you mean "inbox"? add import "@local/inbox"` or `did you mean "str"? add import "std:str"`.
- `"_" cannot be read`. Hint: `give the value a name to read it`.
- `"_" discards a value and declares nothing`, at `_ := …` or `_ :: …`. Hint: ``drop the value with `_ = …`, or give it a name``.
- `a destructuring of only _ keeps nothing`. Hint: ``drop every value with `_ = …` ``.

### 1.5 Naming conventions

Every declared name is written in the case its kind takes:

| Case | Example | Applies to |
| --- | --- | --- |
| Cased as a type | `Repo`, `Http_Request`, `HttpRequest`, `Http_request`, `HTTPRequest`, `In_Review` | types: structs, enums, type aliases and type parameters, and an enum's members, and a plugin's types: a name that starts with a capital and holds a small letter, or is `Ada_Case` without one, as `T` is |
| `Ada_Case` | `Http_Request`, `In_Review` | the language's own style for a type, and a plugin's enum members and words, which `afk install` refuses otherwise |
| `UPPER_SNAKE` | `REPO`, `GIT_WRITES` | constants: every `name :: value`, top-level or in a block, that is not a definition, proc, struct, enum or type alias |
| `lower_snake` | `run_tests`, `repo_jail` | everything else declared: procs, agents, jails, queues, services, parameters, locals, loop variables, struct fields, package directories and `as` names |

- A name is split into words at each `_` and wherever its case changes: `myRepo` is `my` `Repo`, `HTTPRequest` is `HTTP` `Request`, and `SHA256SUM` and `v2` are one word each.
- `lower_snake` writes every word in lower case, `UPPER_SNAKE` every word in upper case, and `Ada_Case` capitalises each word. The words are joined by one `_`, so a leading, trailing or doubled `_` is out of case.
- One leading `_` is allowed on a name that binds a value: a local, a parameter, a loop variable and a name a `match` arm binds, as `_run`, `_changes` and `_x`. It marks the name unread on purpose (§4.3, §6.2), and the rest of the name is cased as before. A field, a proc and a type parameter take none.
- A name out of case is an error whose hint writes it in case: `myRepo` to `my_repo`, `sites` to `SITES`, a struct `repo_info` to `Repo_Info`, an enum member `in_review` to `In_Review`.
- A type's or an enum member's name starts with a capital and holds a small letter, or is `Ada_Case` without one, as `T` and `T2` are. It only has to tell a type from a constant, whose `name :: value` is otherwise written the same, so `Repo`, `Http_Request`, `HttpRequest`, `Http_request`, `HTTP_request` and `HTTPRequest` all load as written, with no warning, mean the same as any other name of their kind, and are written as declared wherever a config uses them. A name in capitals only, `HTTP_REQUEST` or `HTTPREQUEST`, is a constant's case and is an error whose hint names the rule: `a type's name starts with a capital and holds a small letter: rename it to "Http_Request"`. So is a name that starts with a small letter, `deployTarget` or `in_review`. `Ada_Case` stays the language's own style, how the docs and std write their types, and the spelling the hint offers. A plugin's enum members and words stay `Ada_Case`.
- An enum's members are checked as a type's name is, wherever the enum is declared: a member named `result`, `list` or `map` is out of case like any other lower-case member, and a member named `Ok` or `Err` is `Ada_Case` and subject to §2.4's rule for them. A member that differs only in case from an earlier one is left to the duplicate check (§2.4), and a reserved word or `_` is not a member name at all (§1.6).
- Map keys are data and are not checked, and neither are kind names and the names a plugin gives its actions and fields. The members and words that afkd and plugins declare, `On_Fail`, `High`, `Bypass_Permissions`, are `Ada_Case` themselves: a plugin's manifest that declares one in another case, a member of an `[[enum]]`, a `values` word of an `enum` parameter, field or setting, is refused at install (§13.3).
- The eight global built-in types, `int`, `float`, `bool`, `str`, `duration`, `list`, `map` and `result`, are written in small letters (§2.1). Every declared or package type is cased as a type, and a declared struct, enum or type alias cannot take a global type's name, nor `List`, `Map` or `Result`, which a written type reads as the global one.

```afk
Method :: enum { Get, Post }

Http_Request :: struct {
  url: str,
  method: Method,
}

API_BASE :: "https://api.example.com/v2"
PORTS    :: { Blog: 8789, "web-ui": 8788 }

send_request :: proc(request: Http_Request, retry_count: int) -> bool {
  has_url := request.url != ""
  has_url && retry_count > 0
}
```

**Errors**

- `<kind> "<name>" is not <case>`, where `<kind>` is what the name declares: `constant "sites" is not UPPER_SNAKE`, `parameter "phaseName" is not lower_snake`. Hint: `rename it to "<name in case>"`.
- `<kind> "<name>" is not cased as a type`, for a struct, enum, type alias, type parameter or enum member whose name is in the constants' case or starts with a small letter: `struct "HTTP_REQUEST" is not cased as a type`, `type alias "repo_info" is not cased as a type`, `enum member "in_review" is not cased as a type`. Hint: `a type's name starts with a capital and holds a small letter: rename it to "Http_Request"`, naming an enum member's rule as `an enum member's name starts with a capital and holds a small letter: …`. The name offered is the `Ada_Case` one, which always passes.
- For a name that no case can spell, such as `_1`, the hint is `start it with a letter`, after the rule for a type's name.
- `constant "Again" is not UPPER_SNAKE`, for an `Ada_Case` name with a value after `::`, which would declare a type alias were the value a type (§2.14), with the note `an Ada_Case name declares a type alias, and retry is not a type`. Hint: `write AGAIN :: retry`. A `PascalCase` name, `DeployStep :: retry`, gets the note `a PascalCase name declares a type alias, and retry is not a type`. A value longer than 40 bytes or over more than one line is not quoted: the note reads `an Ada_Case name declares a type alias, and its value is not a type`, and the hint `write DEFAULTS :: …`.
- `proc "step" has no block`, for a `lower_snake` or `UPPER_SNAKE` name with a proc type and no block after `::`. Hint: `a proc needs a block, and a type alias is Ada_Case: Step :: proc(…)`, the name in `Ada_Case`.
- `"list" is a global type and cannot be declared`, and the same for `map` and `result`, at a struct, an enum or a type alias declared under one of those names, top-level or in a block. One declared as `List`, `Map` or `Result` is `"List" is read as the global type list and cannot be declared`, and the same for the other two. Hint: `pick another name`.
- `directory "<path>/" cannot be a package: "<dir>" is not a lower_snake name`, where `<dir>` is the first directory of the path that is not one, the last or an outer one, as in `directory "clients/Acme-Corp/" cannot be a package: "Acme-Corp" is not a lower_snake name` and `directory "Clients/acme/" cannot be a package: "Clients" is not a lower_snake name`. Hint: `rename the directory to "<name in case>"`, or `rename the directory to a lower_snake name` where no such name can be made, as for `05-jobs`.

### 1.6 Reserved words

| Group | Words |
| --- | --- |
| Keywords | `package` `import` `proc` `if` `else` `match` `for` `in` `return` `break` `continue` `with` `jailed` `parallel` `struct` `enum` `true` `false` `nil` `self` `mut` `ask` `test` |
| Definition kinds | `agent` `jail` `queue` `service` |
| Prelude | `sh` `exec` `unqueue` `len` `int` `float` `fail` `inspect` `ok` |

`jail` is a definition kind only: a block is confined by the keyword `jailed` (§8.2). `queue` is both a definition kind and a prelude withable, `queue(…)` (§4.12). `agent` heads a constant agent's block, `agent(claude) { … }`, and still names a package's member after a dot, as `claude.agent(…)` does. `match` starts a statement only where a statement starts (§4.14), so it still keys a setting, as fswatch's `match` does (§11.6), and names a member after a dot, as `re.match` does (§14.14). `mut` stands before the name it marks where that name is declared: a local (§4.3), a name a `match` arm binds (§4.14) or a parameter (§6.2). A name is immutable unless it is declared `mut`. `mut` also stands before a call's argument, which passes that variable to a `mut` parameter (§3.7). `ask` stands only in front of a call to an agent or a session, `ask critic(prompt)`, and binds to that call alone (§3.1, §7.3). `test` starts a test block (§19) only at the top level and only before a string literal, `test "rejects a full stop" { … }`, so it still names a member after a dot, as `x.test` does, a map key, as `{ test: 1 }` does, and a call's argument, as `f(test=1)` does; elsewhere it is a keyword, and `test :: proc() { … }` is the error below. A result's members, `Ok(…)` and `Err(…)`, are no reserved words: they are written after a dot, as every member is (§2.13).

- No reserved word may be declared: not as a constant, definition, proc or plugin leaf name, not as an `import … as` name, and not as a package directory's name. A keyword or a definition kind may not name a parameter, a local or a loop variable either. A prelude word names nothing else either: it is in scope everywhere, so no parameter, local, loop variable, arm binding or declaration takes it, and the error is `` `len` is already the prelude function len `` (§12.6); `queue`, which is a definition kind too, keeps the reserved-word error.
- A field, and a map key written as a word, may carry a definition kind's or a prelude word's name, as `r.len`, `Row{ len: 2 }` and `{ len: 2 }` do, since it is read after a `.` or written in a literal or a settings line, where no name is looked up; a keyword is refused there, as below.
- Nothing else is reserved. The std packages, `afkd`, `fs`, `git`, `env`, `time`, `json`, `io`, `os`, `re`, `math`, `csv`, `net`, `path`, `str`, `rnd`, `fn`, `list`, `map` and `bool`, the agent packages `claude` and `codex`, and the trigger kinds are bound only in a file that imports them, and are free names anywhere else. `contains`, `sort`, `reverse`, `unique`, `slice`, `keys`, `values`, `has_key` and `delete_key` are functions of `std:list`, `std:map` and `std:str`, not reserved words, so they are free names too (§14.24, §14.25). `str`, `list`, `map` and `bool` stay the types wherever a type is written, imported or not (§14.19, §14.24, §14.25, §14.9). `int` and `float` stay the prelude's reserved words, and also name the std packages `std:int` and `std:float`, which bind them before a `.` (§14.9). `daemon { … }` is the daemon's settings block wherever it stands, read by the word and the brace after it.

**Errors**

- `"<word>" is a reserved word and cannot be a name`. Hint: `pick another name`. `test` is refused as every reserved word is, as a constant, a proc, a parameter, a local, an `import … as` name and a package directory's name, so `test :: proc() { … }` is `"test" is a reserved word and cannot be a name`.
- `` `mut` marks only a local, an arm's binding or a parameter ``, for a `mut` anywhere else: before a `::` declaration, a loop variable, a struct field or `_`, or before an assignment or an expression statement (§4.3). Its hint says what to write without it, as ``drop the mut: what :: declares never changes``.
- Where the grammar wants a name and finds a keyword, the error is the parser's, as in `` expected a parameter name, found `if` ``. Hint: `` `if` is a reserved word; pick another name ``.
- `directory "<path>/" cannot be a package: "<dir>" is a reserved word`. Hint: `rename the directory`.

**Words from other languages.** A few spellings that other languages use are not words of this one. Each is one error whose hint writes the form this language uses:

- `let x = v`, `var x = v` and `const X = v`: `` `let` is not a keyword `` (or `var`, `const`). At the top level the hint is ``a constant is declared with `::`: write `X :: v` ``; in a block it is ``a local is declared with `:=`: write `x := v` ``, and for `let mut x = v` it keeps the `mut`: ``write `mut x := v` ``.
- `fn`, `def`, `function` and `func` before a name: `` `fn` is not a keyword ``. Hint: ``a proc is declared with `::`: write `deploy :: proc(…) { … }` ``, the name in `lower_snake`. `fn.` is the std package `std:fn` (§14.21), which a file imports.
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

**Integers** are decimal digits, with `_` allowed between two digits: `3`, `1_000`. An integer is 64-bit, so the largest is `9223372036854775807`. A negative value is unary `-` before a literal (§3.2); the least integer, `-9223372036854775807 - 1`, has no literal of its own. There is no hex. `afk lint` asks for `_` in a number of five or more digits, `20_000` rather than `20000`, and `afk fmt` leaves a number as written.

**Floats** are digits, a `.` and digits: `0.5`, `3.0`, `1_250.50`. `_` goes between two digits on either side of the point. A digit is required on both sides, so `.5` and `1.` are errors. There is no exponent form. A float is a 64-bit IEEE double that is never NaN or infinite (§3.2).

**Durations** are one or more parts, each a whole number and a unit, with nothing between them:

- The units are `d` (24 hours), `h`, `m`, `s` and `ms`. They are written largest first, each at most once: `500ms`, `4h`, `7d`, `1h30m`, `2d12h`, `1s500ms`.
- A part may exceed the next unit up, as in `90m` or `1h90m`. A duration is its parts added up, so `1h30m == 90m` and `7d == 168h`, and `afk fmt` leaves a literal as written.
- A duration is a whole number of milliseconds in 64 bits, so the longest literal is `106751991167d7h12m55s807ms`.
- A duration's numbers are whole: `1.5s` is an error, written `1500ms` or `1s500ms`.

**Jitter ranges** are two durations joined by `~`, low first: `1m~3m`. A range is only ever the value of a setting whose schema takes one, such as an `interval` service's `every` (§11.2), and each read of the setting picks a duration uniformly in the range. Spaces around the `~` are allowed, and `afk fmt` drops them.

**Booleans** are `true` and `false`.

**`nil`** is the value of a `T?` that holds nothing (§2.6). It is written only where a `T?` is expected: an argument, a return value, a struct field, an `=` to a `T?` place, an item of a list of `T?`, a parameter's default, and either side of `==` or `!=`.

**Enum values** are a `.` directly followed by a member's name, `Staging`, where an expression starts. The value belongs to the enum its context expects (§2.4).

**Lists** are `[a, b, c]`, items separated by commas. A list on one line has no space inside its brackets and no trailing comma; a list over several lines ends every item, the last one included, with a comma. `[]` is the empty list. A setting writes a list without its brackets, `paths "docs/", "README.md"` (§5.3); code and constants always write them.

**Maps** are `{ key: value, … }`, with the comma rules of lists. A key is literal: a bare identifier key is the string of its spelling and is never looked up, and a key that is not an identifier is quoted, `{ "web-ui": 8788 }`. `afk fmt` writes an identifier key bare. `{}` is the empty map. Lists and maps are typed in §2.3.

```afk
RETRIES :: 3
BIG     :: 1_000_000
PARK_AT :: 0.92
BUDGET  :: 1_250.50
POLL    :: 1h30m
WEEK    :: 7d
SLOW    :: 1s500ms
VERBOSE :: false
CHECKS  :: ["cargo fmt --check", "cargo clippy -- -D warnings"]
SITES   :: { blog: "/srv/blog", "web-ui": "/srv/web ui", "日本": "/srv/日本 ✓" }
```

A jitter range in its one place, a setting's value:

```afk
import "svc:interval"

poll :: service(interval) {
  every 4m30s~7m

  on_run proc(_run) {
    $ ./sync-inbox.sh
  }
}
```

**Errors**

- `` invalid number `<text>` ``, for a number that does not read. Its hint says why: ``` `_` goes between two digits, as in `1_000` ```, ``write `1.0` `` or ``write `0.5` `` for a missing digit, ``a float is digits, `.` and digits, as in `1.5`; there is no exponent``, `numbers are decimal; there is no hex`, `the largest integer is 9223372036854775807`, `the float is too large`, and ``a duration's numbers are whole, as in `1500ms` or `1s500ms` `` for `1.5s`.
- `` invalid duration `<text>` ``, for a duration that does not read. Its hint writes the duration in order, each unit once with its numbers summed: ``a duration's units go from largest to smallest, each once: write `1h30m` `` for `30m1h`, `` write `3h` `` for `1h2h`, ``a duration has no spaces inside: write `1h30m` `` for `1h 30m`. The other hints are ``unknown unit `min`; a duration's units are `d`, `h`, `m`, `s` and `ms` ``, ``each part of a duration is a number and a unit, as in `1h30m` `` and `the duration is too large`.
- `a jitter range runs from low to high`, for `3m~2m`. Hint: `write 2m~3m`.
- `a jitter range needs two different durations`, for `2m~2m`. Hint: `write one duration for a fixed value`.
- `a jitter range is written lo~hi, not lo to hi`. Hint: `write 2m~3m`.
- `` `..` is not an operator ``. Hint: ``a jitter range is `2m~3m`; `..<` is the loop range``.
- `` unexpected `~` ``, for a range anywhere but a setting's value. Hint: ``` `~` makes a jitter range only as a setting's value, `every 1m~3m`, or marks a named-only parameter: `proc(~at: int)` ```.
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

**Interpolation.** `#{expr}` in either kind of string inserts the value of one expression of type `str`, as it is. It takes no other type: an int, float, duration, bool, `time.Time` or enum value is written as text by a call, `int.to_str(n)`, `float.to_str(x)`, `duration.to_str(d)`, `bool.to_str(b)`, `time.to_str(t)` or `str.from_enum(e)` (§14.9, §14.27, §14.8, §14.19), as in `#{int.to_str(n)}`.

- `##{` is a literal `#{`, and `$NAME` is never touched: it reaches the shell or the agent as written.
- The text is inserted as it is in every string, including the one `sh(…)` runs. Only on a `$` line is it shell-quoted (§4.10).

<!-- validate: steps -->
```afk
title := "Ship the café menu — メニュー ✓"
quote := "she said \"ship it\"\n\tand left"
ratio := 0.75
took := 1h + 59m + 31s
prompt := ``
  Implement "#{title}", try #{int.to_str(1 + 1)} of 3.
  Start your answer with `## Plan`, and write ##{name} as it is.
  Leave $AFKD_SCRATCH_DIR to the shell.
  ``
$ printf '%s\n' #{prompt} #{quote}
$ echo #{float.to_str(ratio)} #{duration.to_str(took)}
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
- `cannot interpolate a <type>`. For an int, a float, a bool, a duration, a `time.Time` or an enum none of whose members carries a value the hint is `write #{<call>}` with the call that gives its text: `write #{int.to_str(n)}`, `write #{float.to_str(x)}`, `write #{bool.to_str(b)}`, `write #{duration.to_str(d)}`, `write #{time.to_str(t)}` and `write #{str.from_enum(e)}`. For a list, a map or an `afkd.Process_Result` the hint is `#{…} takes a str`. For a struct, a handle or an error it is `interpolate one of its fields: #{<name>.<field>}`, for a `T?` it is `<name> may be nil: #{<name> ?? "…"}, or check it first: if <name> != nil { … }`, and for a proc value it is `a proc value is code, not text: interpolate a name kept beside it`.

## 2. Types

The language is statically typed: every expression's type is known at load, before anything runs. Constants and locals infer their types, and parameters and return types are written (§2.11).

### 2.1 The types

| Type | Values | Written | Section |
| --- | --- | --- | --- |
| `int` | 64-bit whole numbers | `3`, `-1`, `1_000` | §2.2 |
| `float` | 64-bit doubles, never NaN or infinite | `0.92`, `-1.5`, `1_250.50` | §2.2 |
| `bool` | truth values | `true`, `false` | §2.2 |
| `str` | text | `"…"`, a backtick string | §2.2 |
| `duration` | lengths of time | `500ms`, `1h30m`, `7d` | §2.2 |
| `list[T]` | ordered items of one type | `[ "blog", "docs" ]` | §2.3 |
| `map[K, V]` | keys of type `K`, a `str` or an enum, to values of type `V` | `{ blog: "/srv/blog" }` | §2.3 |
| `result[T, E]` | a `T` that worked or an `E` that did not | `Ok(3)`, `Err("no lane")` | §2.13 |
| enum types | a member of a declared set | `Target.Staging`, `Staging` | §2.4 |
| struct types | declared records | `Repo{ path: "/srv/afkd" }` | §2.5 |
| `T?` | a `T` or `nil` | `str?`, `nil` | §2.6 |
| proc types | a proc of the signature | `proc(dir: str) -> bool` | §2.7 |
| `afkd` types | the runtime's values | `afkd.Run`, `afkd.Process_Result` | §2.8 |
| agent types | an agent of one kind, and its session | `claude.Agent`, `claude.Session` | §2.8 |
| error types | why a call failed | `fs.Error`, `kanban.Error` | §2.9 |
| handle types | items a plugin hands over | `kanban.Card` | §2.10 |
| type aliases | the values of the type it names | `Paths`, for `list[str]` | §2.14 |

```text
type           = base [ '?' ]
base           = 'int' | 'float' | 'bool' | 'str' | 'duration'
               | 'list' '[' type ']' | 'map' '[' type ']'
               | 'result' '[' ( type | 'nil' ) ',' type ']'   (§2.13)
               | qualified_name [ '[' type { ',' type } ']' ]   (§2.5)
               | proc_type                          (§2.7)
               | '(' type ')'
qualified_name = identifier [ '.' identifier ]
```

- Only the primitives, `list`, `map` and `result` are global, and all eight are written in small letters (§1.5). Every other type lives in a namespace: the runtime's in `afkd`, an agent kind's in its `ai` package (`claude.Agent`), a std package's error in that package (`fs.Error`), a plugin's under its leaf (`kanban.Card`), and a config's own structs, enums and type aliases in the package that declares them, read from another package as `shared.Repo`.
- A std type is written under the name the file imports its package as, so a file that writes `afkd.Run` imports `"afkd"`.
- There is no subtyping between any two types, and nothing converts implicitly.
- An agent or session type takes no type in brackets, `claude.Agent` (§2.8): a reply type is written in one place only, at the call, `ask critic[list[Bad_File]](…)` (§7.3). Only a struct or a type alias that takes type parameters names its types in brackets, `Pair[int, str]` (§2.5). A `?` after an agent type makes the agent optional, `claude.Agent?`.
- A type is written as a parameter's, a return's, a field's or a local's type, and in the brackets of the one call that takes a type: `json.decode[list[Row]](text)` (§3.7, §14.10).

**Errors**

- `unknown type "<name>"`. Its hint names the nearest type, as in `did you mean "str"?` for `strng`, or else lists what a type can be: `the types are int, float, bool, str, duration, list[T], map[K, V], result[T, E], an enum, struct or type alias of this package or an imported one, and qualified types: a std package's types such as claude.Agent and fs.Error, and a plugin's handle types such as kanban.Card`.
- `unknown type "string"`, for `string` where a type is written. Hint: `write str` (§2.2).
- `unknown type "List"`, `unknown type "Map"` and `unknown type "Result"`, for `List`, `Map` or `Result` where a type is written, a type alias's included. Hint: `write list`, `write map` or `write result`. Each word is reported once, nested ones too, and the file is checked on as if it said `list`, `map` or `result`.
- `unknown type "queue"`, and the same for `jail`, `scope` and `service`. Hint: ``built-in types live in afkd: write `afkd.Queue` ``. For `agent` the hint names the kind's own type, ``an agent's type names its kind: write `claude.Agent`, `codex.Agent` or a plugin's `<leaf>.Agent` ``.
- `unknown type "afkd.<name>"`, for a name `afkd` does not declare. Hint: `the afkd types are afkd.Run, afkd.Outcome, afkd.Scope, afkd.Service, afkd.Jail, afkd.Queue, afkd.Priority, afkd.Daemon, afkd.Process_Result, afkd.Process_Error, afkd.Error, afkd.Daemon_Error`, or the nearest of them, as in `did you mean "afkd.Run"?`.

### 2.2 Primitive types

| Type | Holds | Operators |
| --- | --- | --- |
| `int` | whole numbers from −2⁶³ to 2⁶³−1 | `+ - * /`, unary `-`, comparison and ordering |
| `float` | 64-bit IEEE doubles, never NaN or infinite | `+ - * /`, unary `-`, comparison and ordering |
| `bool` | `true` and `false` | `!`, `&&`, `\|\|`, comparison |
| `str` | UTF-8 text | built with `#{…}` (§3.2), comparison, byte-wise ordering |
| `duration` | whole milliseconds, 64-bit, negative too | `+` and `-` with a duration, unary `-`, comparison and ordering |

- Nothing converts implicitly. `float(n)` and `int(x)` convert between the number types; `int` drops the fraction, rounding toward zero, and fails the run when the result is outside the 64-bit range. Text becomes a number through `int.from_str` and `float.from_str`, and a `bool` through `bool.from_str` or the more lenient `bool.parse_str` (§14.9), and a value of another type becomes text through a call, an int, a float or a `bool` through `int.to_str`, `float.to_str` and `bool.to_str` (§14.9), a duration through `duration.to_str` (§14.27), a `time.Time` through `time.to_str` (§14.8) and an enum value through `str.from_enum` (§14.19). `#{…}` takes only a `str` (§1.8).
- `len(s)` counts a string's characters, its Unicode scalar values, not its bytes.
- **`str` is the text type, and `str.` the text package.** `str` is read as the type wherever a type is written, and `str` the package only before a `.` in code (§14.19), so the two never meet: a file that imports `std:str` still writes `name: str`, and so does one that imports it `as text`. Neither word is reserved (§1.6), and nor is `string`, which is free for a local or a parameter. Nor are `list`, `map` and `result`: each is a type only where a type is written (§2.1), and free for a local or a parameter, which is read and indexed as any other.
- The operators are §3.

<!-- validate: steps -->
```afk
done := 3
total := 4
ratio := float(done) / float(total)
budget := int(ratio * 7.0)
pause := 1m30s + 500ms
label := "#{int.to_str(done)}/#{int.to_str(total)} — 進捗"
if ratio >= 0.5 && pause < 2m {
  $ echo #{label} #{float.to_str(ratio)} #{int.to_str(budget)} #{duration.to_str(pause)}
}
```

The `$` line prints `3/4 — 進捗 0.75 5 1m31s`.

**Errors**

- `` expected float, found int ``, for an int where a float goes. Hint: `write 1.0`. The reverse, `float(1.5)`, is `expected int, found float`, whose hint is `write int(1.5), which drops the fraction`.
- `prelude function "int" is not a value`, and the same for `float`. Hint: `call it: int(…)`.
- `unknown type "string"`, for `string` where a type is written, as in `proc(name: string)`. Hint: `write str`. It is reported once per site, inside `list[…]`, `map[…, …]`, a `?` and a proc type too.
- The operator errors are §3.2's and §3.3's.

### 2.3 Lists and maps

- `list[T]` is an ordered sequence of `T`s, indexed from `0` (§3.6).
- `map[K, V]` maps keys of type `K` to `V` values. The key type is always written: a `str` or an enum whose members carry no values, as in `map[str, int]` and `map[Target, int]`.
- An index, a `for`, `map.has_key` and `map.delete` take a `K`, so a `Member` key takes the map's enum, `counts[Staging]`, and `map.keys` gives a `list[K]` (§2.4, §14.25). A map keyed by `str` takes no enum value, and one keyed by an enum no string: `names[str.from_enum(t)]` keys a `str` map by a member's name.
- A literal where a `map[Target, V]` is expected, or beside one across `==` or `!=`, writes each key as a member's name, `{ Staging: 1 }`, as a `Member` there takes the enum (§2.4). Anywhere else a literal is keyed by `str`, so a constant map is a `map[str, V]`; a table keyed by an enum is a typed local's, or a proc's that returns a `map[Target, V]`.
- Reading a key gives a `V?`, since the key may be missing (§2.6).
- A literal's items, or its values, share one type: the first item's. A `Member` item takes the enum a typed context gives, or the one the first item names.
- An empty `[]` or `{}` takes its item type from where it stands: an argument, as in `list.concat(xs, [])`, or an assignment to a typed local or field. Where nothing gives it one, such as `x := []`, it is an error.
- A list or map is copied on assignment and on every call (§2.12), and changed only through the name that holds it (§4.4).
- Maps iterate in byte-wise key order (§4.6). `len` counts items or entries, `list.contains` and `map.has_key` look for one (§3.3), and `list.concat` joins two lists (§14.24). `list.sort`, `list.reverse`, `list.slice` and `list.unique` give a new list from one (§14.24), and `map.keys` and `map.values` list a map's keys and values in key order (§14.25).

<!-- validate: steps -->
```afk
mut repos := ["blog", "web-ui", "日本語サイト"]
ports := { blog: 8789, "web-ui": 8788 }
mut served: map[str, bool] = {}
for repo in repos {
  served[repo] = ports |> map.has_key(repo)
}
list.push(mut repos, "docs")
$ echo #{int.to_str(len(repos))} #{int.to_str(len(served))} #{int.to_str(ports["blog"] ?? 0)}
```

**Errors**

- `list items share one type: expected <type>, found <type>`, and `map values share one type: …`. The hint writes the item as the first one's type where a literal can be, as in `write "3"`, and otherwise says `every item has the first item's type, <type>`.
- `cannot infer the item type of an empty list`, and `cannot infer the value type of an empty map`. Hint: `write it where its type is known, such as an argument or an assignment to a typed local`.
- `expected str, found int`, for a key that is not of the map's key type, here `str`. Hint: `write "1"`. For a `map[Target, int]` keyed by `"Staging"` it is `expected Target, found str`, hint `write Staging`.
- `a map's type names its key and its value`, for a map type written with one type, as in `seen: map[int]`. Hint: `write map[str, int]`. The map is read as that, so nothing else is reported of it.
- `<K> cannot key a map`, for any other key type, as `int cannot key a map` for `map[int, str]`, a type parameter's `T cannot key a map` for `map[T, int]` (§6.7), and an enum whose members carry values. Hint: `a map is keyed by str or by an enum whose members carry no values, as in map[str, str]`, with the map's own value type.
- `Target has no member "stagng"`, for a literal's key where a `map[Target, V]` is expected. Hint: `did you mean staging?`.

### 2.4 Enums

```text
enum_decl = identifier '::' 'enum' '{' member { ',' member } [ ',' ] '}'
member    = identifier [ '(' type { ',' type } [ ',' ] ')' ]
enum_val  = identifier | qualified_name '.' identifier         (Staging, Target.Staging, shared.Target.Staging)
member_build = enum_val '(' expr { ',' expr } [ ',' ] ')'      (Failed("red", 101), Build.Failed("red", 101))
```

An enum is a closed set of names, declared at the top level of a package or in a block (§5.1, §5.4). A member may carry values, each member its own.

- The enum's name and its members are cased as a type (§1.5), `Target` and `In_Review`, or `In_review` and `InReview`, which load as written. It has at least one member, no member twice, and no two members that differ only in case.
- **`Member`**, written bare, is a value wherever the expected enum is known: an argument by position or by name, a return value, a parameter's or a field's default, a typed local, an assignment to a local or field that holds the enum, a struct literal's field, either side of `==` or `!=` whose other side is the enum, the second argument of `list.contains` over a list of it, a key or a value of a map of it, `counts[Staging]` and `map.has_key(counts, Staging)`, an item of a list whose item type is known, a setting, and a match arm's pattern (§4.14). There the bare word is that enum's member before any other name of its spelling, a local, a constant or a type's included: with a struct `Staging` beside `Target`, `t: Target = Staging` is the member. Elsewhere the value is written in full, `Target.Staging`, or `shared.Target.Staging` for another package's enum, and a bare member's name where no enum is expected is an unknown name (below).
- Enum values compare with `==` and `!=`, only against values of the same enum, and are not ordered. They do not interpolate (§1.8), and they are list items and map keys.
- An enum and a `str` never convert into each other: `str.from_enum(t)` (§14.19) gives the member's name as a string, as in `#{str.from_enum(t)}`.
- `Target` alone is a type, not a value, and no literal builds one.
- **afkd's and plugins' enums** are the sets afkd or a plugin defines for a setting or an argument. Code writes their values the same way, `at=Bottom`, and so does the call that makes an agent, `effort=High` (§7.2). A setting in a body takes the bare word, `keep_runs On_Fail` (§5.3), and a member of a config's own enum in a struct constant's settings is written as code writes it (§5.3).
- **A plugin's own enum.** A plugin's manifest may declare enums of its own (§13.3), typed `<leaf>.<Enum>`, `desk.Priority`, which its handles' fields, its actions' parameters and what they return may be. Each is an enum of plain members held to every rule above, its members `Ada_Case` as a config's own are and a manifest that spells one otherwise refused (§13.3): `Urgent` where its type is known and `desk.Priority.Urgent` elsewhere, a constant included, a bare word in a setting of it, `min_priority High`, or the member in full or a constant of it, `min_priority desk.Priority.High`, and a JSON string of the member's name to the plugin. An alias of it names its members as it does, `Prio.Urgent` beside `Prio :: desk.Priority` (§2.14).
- A set of strings is not a type: `target: "staging" | "production"` is an error whose hint is the enum to declare.

**Members that carry values.** A member may declare the types of values it carries, in order: `Failed(str, int)`.

- A member is `Name`, or `Name(type, …)` with at least one type, which follow the comma rules of lists (§1.7). Each is any type a struct field may have (§2.5): a primitive, a list, a map, a struct, another enum, a `T?` or a result. The places have no names. One enum may mix members that carry values with members that carry nothing, and an enum none of whose members carries a value is a set of names, with every rule above.
- **Building.** `Failed("clippy is red", 101)` builds one, its values in the member's order, wherever `Member` stands, and `Build.Failed(…)` or `shared.Build.Failed(…)` elsewhere. Each value is checked against its place's type. A constant and a parameter's default may be one, `X :: Build.Running(2)`.
- **Reading.** Only `match` reads the values, by position: `Failed(why, code)` binds each as a local of the arm, and `_` in a place binds nothing (§4.14). There is no field or index on such a value.
- **Comparing.** Two values compare with `==` and `!=`, member and values both, when every place's type compares, as a struct's fields do (§2.5). A member that carries nothing is unequal to one that carries values.
- **Text and keys.** No enum interpolates (§1.8): `str.from_enum` gives a member's name as a `str` (§14.19). An enum with a member that carries values also keys no map; match it first and use what an arm reads, or take the member's name alone with `str.from_enum`, which leaves the values out. It is still a list item.
- **Descriptions.** `///` lines above a member describe it (§1.2), which is where it says what its places mean. A typed reply's schema carries them (§7.4).
- **Settings.** An enum is set in a struct constant's settings bare, `stage Canary`, or as `stage Stage.Canary` or a constant of it (§5.3). One with a member that carries values is set as code writes it, `stage Running(2)` or `state Queued`, in full, `Build.Running(2)`, or as a constant of it.
- **`Ok` and `Err`.** A member named `Ok` or `Err` carries no values: `Ok(…)` and `Err(…)` build a result (§2.13), wherever they stand. A plain `Ok` member, as in `Verdict :: enum { Ok, No }`, is an ordinary member, and `Ok` where a `Verdict` is expected is that member, not a result.

<!-- validate: decl -->
```afk
Ran :: struct { sha: str, took: duration }

/// Where an issue's build stands.
Build :: enum {
  Queued,
  /// It builds, on the lane it was given.
  Running(int),
  /// The gate said no: why, and the exit code.
  Failed(str, int),
  Done(Ran),
}

state_of :: proc(name: str) -> Build {
  if name == "ops" {
    return Running(2)
  }
  Build.Failed("clippy is red — 赤", 101)
}

report :: proc(name: str) {
  match state_of(name) {
    Queued => io.println("#{name} waits")
    Running(lane) => io.println("#{name} on lane #{int.to_str(lane)}")
    Failed(why, _) => fail("#{name}: #{why}")
    Done(ran) => $ echo #{name} #{ran.sha} #{duration.to_str(ran.took)}
  }
}
```

```afk
import "std:list"
import "std:str"

import "@acme/kanban"

Target :: enum { Staging, Production }

ship :: proc(target: Target) {
  if target == Production {
    $ ./deploy --prod
  }
  $ ./deploy --target #{str.from_enum(target)}
}

pick :: proc(urgent: bool) -> Target {
  if urgent { return Production }
  Staging
}

release :: service(kanban) {
  board     "Releases — リリース"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Ready — 出荷待ち"

  on_run proc(_run, card) {
    target := pick(card.labels |> list.contains("urgent"))
    ship(target)
    shipped := [Target.Staging, Production]
    if shipped |> list.contains(target) {
      _ = kanban.move_to(card, "Shipped — 出荷済み", at=Bottom)
    }
    $ echo #{card.title} went to #{str.from_enum(target)}
  }
}
```

**Errors**

- `an enum declares at least one member`. Hint: ``write its members: `Name :: enum { A, B }` ``.
- `member "<member>" is declared twice`, with a note at the first. Hint: `delete one`.
- `enum member "<member>" is not cased as a type`, for a member such as `in_review` or `POST`, the hint `an enum member's name starts with a capital and holds a small letter: rename it to "In_Review"`, `"Post"`. A member such as `InReview` or `Http_put` is cased as a type and loads with no finding (§1.5).
- `unknown name "<Member>"`, for a member's bare name where no enum is expected, `x := Staging`, a parameter's or a field's default that shows no type, or an argument no parameter takes, and for the expected enum's lack of it where another enum has it, `Staging` for a `Http`: it names nothing, so only the enum written in front of it says which. Hint: `did you mean Target.Staging?`, or, when several enums have the member, `did you mean Http.Get or Method.Get?`. A std package's enums count among them, an agent package's `Effort` and `time.Weekday`, so `effort := High` is `did you mean claude.Effort.High?` and `day := Fri` is `did you mean time.Weekday.Fri?`.
- `<Enum> has no member "<member>"`. Hint: `did you mean Target.Staging?`, or `its members are Target.Staging and Target.Production`, for a member written in full; for a bare `Member` an enum is expected of, and another enum has, they are `did you mean Staging?` and `its members are Staging and Production`. A bare word no enum has is the unknown name any word is, hinted with the nearest member in full, `did you mean Target.Staging?`.
- `expected Target, found str`, for a string where the enum goes. Hint: `write Staging`. For a setting of an enum with a member that carries values, the hint writes the member as a build does, `write Queued` for `"Queued"`, and `its members are Queued and Running(…)` for a string that names none.
- `expected str, found Target`. Hint: `write str.from_enum(t)`.
- `cannot interpolate a Target`, for `#{t}` of an enum none of whose members carries a value. Hint: `write #{str.from_enum(t)}`.
- `cannot compare Target with str`. Hint: `write Production`. Between two enums it is `cannot compare Target with Http`, hint `compare values of one type`.
- `cannot order Target`. Hint: `enum values are not ordered: compare them with == or !=`.
- `enum "Target" is a type, not a value`. Hint: `write one of its members: Target.Staging`. For a plugin's own enum it is `desk.Priority is an enum of plugin desk, not a value`, hint `use it as a type: desk.Priority, or a member: desk.Priority.Urgent`.
- `a Target cannot be built from a literal`. Hint: `an enum value is Name.Member, or Member where its type is known`.
- `unknown name "<word>"`, for a bare word that is no member of a plugin action's enum argument. Hint: `did you mean Top?`, or `write one of Top or Bottom`.
- `expected enum { Top, Bottom }, found str`. Hint: `write Bottom`.
- `a type is not a set of strings`. Hint: ``declare an enum and name it here: `Target :: enum { Staging, Production }` ``, named after the parameter, field or proc.
- `the values a member carries have no names`, for `Failed(why: str)`. Hint: `write Failed(str)`, the member's types as written. A build with a named value, `Failed(why="red", code=1)`, is the same error, hint `drop the names: Failed("red", 1)`.
- `a member's ( ) hold at least one type`, for `Failed()`. Hint: `write Failed alone, or the types it carries: Failed(str)`.
- `` trailing `,` in a one-line value type list ``, hint `` drop it; only a value type list spanning lines ends in `,` ``, and `` missing `,` between value types ``, hint `` separate value types with `,` ``, as for lists.
- `Build.Failed takes 2 values, found 1`, for too few or too many values, the enum written in even for `Failed(…)`. Hint: `write a value for each of Failed(str, int)`.
- `Build.Failed takes 2 values`, for `Failed` or `Build.Failed` without its values. Hint: `write Failed(…, …) with a value for each of Failed(str, int)`, the member as written.
- `Build.Queued takes no values`, for `Queued(1)`. Hint: `write Queued`, the member as written.
- `unknown name "Running"`, for `Running(2)` where no enum is expected, as for `Member`, with the hint `did you mean Build.Running(…)?`, one `…` for each value, written the same for a local, `x := Running(2)`, and for a parameter's default, `lane := Running(1)`.
- `cannot interpolate a Build`, for an enum with a member that carries values, which has no one name to write. Hint: `match it first, then interpolate what an arm reads`.
- `Build cannot key a map`, for such an enum as a map's key type, `map[Build, int]`. Hint: `a map is keyed by str or by an enum whose members carry no values, as in map[str, int]`. Its value as a key of a `str` map is `expected str, found Build`, hint `match it first, then interpolate what an arm reads`.
- `Build values cannot be compared`, for an enum with a place whose type does not compare, as a proc or a result. Hint: `match them and compare what the arms read`.
- `a member named Ok cannot carry values`, and `a member named Err cannot carry values`, for `Ok(int)`. Hint: `Ok(…) builds a result; pick another name for the member`.

### 2.5 Structs

```text
struct_decl = identifier [ '[' identifier { ',' identifier } ']' ] '::' 'struct'
              '{' field { ',' field } [ ',' ] '}'
field       = identifier ( ':' type [ '=' expr ] | ':=' expr )
struct_lit  = qualified_name [ '[' type { ',' type } ']' ] '{' [ inits ] '}'
inits       = init { ',' init } [ ',' ]
init        = identifier [ ':' expr ]
```

- A struct is a record type: `Name :: struct { field: type, … }`, with at least one field. Its name is cased as a type (§1.5), its fields `lower_snake`, and its fields follow the comma rules of lists (§1.7).
- A literal is `Name{ field: value, … }`. A field may carry a default, a load-time value as a constant's is (§5.2): `retries := 3`, whose type is the default's, or `stage: Stage = Canary`, a value of the field's type. As on a parameter (§6.2), a default that does not show its type, an enum member written `Member`, an empty list or map, or `nil`, is written with it: `notify: str? = nil`, not `notify := nil`. A literal may leave a defaulted field out, and the field then holds its default. A field whose written type is `T?` may be left out too, and is then `nil`; it may still be written `nil`. Every other field is required. `afk fmt` keeps each field in the spelling it is written in.
- **A proc field** is an ordinary value field: `on_done: proc() = notify_done` or `on_done := notify_done` gives it a named proc as its default, which a literal that leaves it out holds and `job.on_done()` runs; `on_fail: proc()?` may be left out, is then `nil`, and is called after a nil check, as any `proc()?` is (§2.7). A proc field with neither a default nor `?` is required.
- **A field alone** is filled from the name in scope: `path` is `path: path`, the local or parameter `path`, typed as any field value is. Bare and written fields mix in any order, `Repo{ path, branch: MASTER, checks }`. Only a plain name has the short form, so `Repo{ cfg.path }` and `Repo{ pick() }` are errors. A constant is `UPPER_SNAKE` and a field `lower_snake` (§1.5), so a field alone never names a constant. A `{` opens a literal whose first field is written alone only after a type's name, a capital first and a lower-case letter in it, as `Repo` or `Http_Request`, so a struct named `T` writes its first field as `field: value`. `afk fmt` writes `path: path` as `path`, and keeps every other `field: value` as written. A map's keys and a struct constant's body keep their forms (§2.3, §5.3).
- A struct type goes wherever a type does: a parameter, a return value, a list or map item, another struct's field, a `T?`.
- `repo.path` reads a field. On a local or a parameter, `repo.branch = "main"` changes that copy only (§2.12). A constant of a struct type is immutable.
- `==` and `!=` compare every field. A struct compares only when all its fields do, so one holding a proc value, an `afkd.Process_Result` or an `afkd.Run` does not compare. An enum whose members carry values compares the same way, member and values, only when every place's type does (§2.4).
- A struct does not interpolate; interpolate a field. There are no methods or embedding.
- **Type parameters.** A struct takes them in brackets on its name, `Box[T] :: struct { value: T, seen: list[T] }`, as a proc does (§6.7), and is then written with its types wherever a type is written, `Box[int]`, `list[Box[str]]`: a parameter, a field, a call's reply type, `ask critic[Box[int]](…)`, `json.decode[Box[int]]`, whose JSON shape is the struct's with its types written in. A literal reads its types from the brackets after its name, `Bag[int]{ items: [ ] }`, then from the type expected where it stands, such as the annotated local it goes to, then from its fields' values, an empty `[ ]` or `{}` and a `nil` checked last. Its types are matched exactly, so a `Box[int]` does not stand where a `Box[int?]` is wanted. A struct holds itself only with its own type parameters, `Tree[T] :: struct { value: T, kids: list[Tree[T]] }`, and one with type parameters is declared at the top level.
- **A plugin's own struct.** A plugin's manifest may declare structs of its own (§13.3), typed `<leaf>.<Struct>`, `helpdesk.Account`, built, read, copied and compared as a config's own struct is, with the defaults the manifest gives: a literal may leave a defaulted field out, `helpdesk.Account{ token: KEY }`, the value then holding the default, and a field with none is required unless it is `T?`. A field the manifest marks `secret` holds a credential that afkd shows as `***` wherever it prints it (§13.3). An alias of it builds it as its own name does, defaults and secret included, `Acct{ token: KEY }` beside `Acct :: helpdesk.Account` (§2.14).
- **Written as a body.** A top-level constant of a struct type may be written as a settings body (§5.3) in place of the literal: `DEV_TEAM :: Team { key "DEV"  labels "基盤" }`. It is the constant the literal of the same fields makes, the same value, immutable and compared as the struct is, and read as `DEV_TEAM`, or `team.DEV_TEAM` from another package. Its name is `UPPER_SNAKE` (§1.5), as any constant's. A proc field written in place, `on_done proc() { … }`, runs as the proc `<CONSTANT>::<field>`, `DEV_TEAM::on_done`, a node of the call graph that a call through a value of the struct's type, `team.on_done()`, reaches in every constant of it. The header names a struct of this package or of an imported one, itself or through a type alias that takes no type parameters, `IntBox :: Box[int]`, which gives `BOXED :: IntBox { value 7 }` its types. A struct that takes type parameters, named by itself or through an alias that takes them, is written as a literal with its types instead. `afk lint` asks for the body of a top-level constant whose whole value is a literal of a struct a body may name, the `struct-constant-body` rule (§16.4), and `afk fmt` writes it, reading the packages of the tree it formats: a literal with no types in brackets, of a struct or alias that takes no type parameters, which those declarations place, is written as a body; a literal whose struct they do not place, a plugin's or conf pack's struct, a literal in code, a list or an expression, one with a code value (`if`, `match`, `with`, `jailed`, `parallel`, an inline proc, a `$` command) for a field, and one holding or inside a `// fmt: off` are left as written. A constant of a `_test.afk` file (§19.2), which may hold no settings body, is neither reported nor rewritten.

<!-- validate: decl -->
```afk
Repo :: struct {
  path: str,
  branch: str,
  retries := 3,
  checks: list[str],
  note: str?,
}

MASTER :: "master"

AFKD_REPO :: Repo {
  path   "/srv/afkd"
  branch MASTER
  checks "cargo test --workspace"
}

nightly :: proc(repo: Repo) {
  match git.fetch("origin", repo.branch) {
    Ok(_) => {}
    Err(fetched) => fail("git fetch: #{fetched.message}")
  }
  for check in repo.checks {
    match sh(check, timeout=30m) {
      Ok(_) => {}
      Err(r) => fail("#{check}: #{r.message}")
    }
  }
}

nightly_branch :: proc() -> Repo {
  mut copy := AFKD_REPO
  copy.branch = "nightly/#{AFKD_REPO.branch}"
  copy
}

local_repo :: proc(path: str) -> Repo {
  branch := "main"
  Repo{ path, checks: ["cargo test --workspace"], branch, retries: 5 }
}
```

**Errors**

- `a struct declares at least one field`. Hint: ``write its fields: `Name :: struct { field: type, … }` ``.
- `Box takes 1 type: write Box[…]`, for a bare `Box` or another count of types where a type is written; `Pair takes 2 types: write Pair[…, …]` for two.
- `cannot tell which type T of Box is`, for a literal whose types nothing gives. Hint: `write it in brackets, Box[str]{ … }, or give the local it goes to a type`.
- `Box takes 1 type in its brackets, found 2`. Hint: `write one type for each of T, in order`. `Row takes no type in brackets`, after a struct that takes none. Hint: `drop the brackets: Row{ … }`.
- `Weird holds itself as Weird[list[T]]`, for a struct that reaches itself with a type that holds its own type parameter. Hint: `a struct holds itself with its own type parameters, Weird[T]`. `Grows reaches Grows5 with a type made of more than 256 types`, or `… a type that nests deeper than 32 levels`, for one whose fields reach a type past an instance's bounds (§6.7). Hint: `hold a struct with types that do not grow at each step, such as its own type parameters`. `Loop reaches more than 1024 structs, each with its types`, for one whose fields reach more. Hint: `hold fewer structs in its fields, or hold them with the types it is given rather than new ones built from them`.
- `a struct with type parameters is declared at the top level`, for one in a block. Hint: `move Inner to the top level of the file`.
- `field "<field>" is declared twice`, with a note at the first. Hint: `delete one`.
- `Repo is missing field "checks"`, or `fields "branch" and "checks"`, for a literal that leaves out a field with no default whose type is not `T?`, a proc field included. Hint: `add checks: … to the literal`, the same for a plugin's own struct.
- `nil has no type of its own`, `cannot infer the item type of an empty list` and `cannot infer the value type of an empty map`, for a field default `notify := nil`, `tags := [ ]` or `labels := {}`, and `unknown name "Canary"` for `stage := Canary`. Hint: ``write `notify: T = default` ``, or `did you mean Stage.Canary?`.
- `Repo has no field "<field>"`. Hint: `did you mean "path"?`, or `its fields are path, branch and checks`.
- `field "<field>" is set twice`, with a note at the first. Hint: `remove one of them`.
- `a field alone takes a plain name`, for `Repo{ cfg.path }` or `Repo{ pick() }`. Hint: `write path: cfg.path`, or `write name: pick()`. A value with no name of its own, `pick()`, fills no field, so the literal is also missing one.
- `"<name>" is not declared`, for a field alone with nothing of its name in scope, a constant's value included, where no local is. Hint: `give it a value: path: …`. A field alone that is no field of the struct is `Repo has no field "<field>"`, as a written one is.
- `expected Repo, found map[str, str]`, for a map where the struct goes. Hint: `build a Repo with Repo{ … }`.
- `struct "Repo" is a type, not a value`. Hint: `build one with Repo{ … }`. For a plugin's own struct it is `helpdesk.Account is a struct of plugin helpdesk, not a value`, hint `build it: helpdesk.Account{ … }`.
- `int is not a struct`, for a literal of a type that is not one. Hint: `a literal Name{ field: value } builds a struct, declared with Name :: struct { … }`.
- `cannot assign to constant "AFKD_REPO"`, for a struct written as a literal or as a body. Hint: `constants are immutable; copy it into a local with mut copy := <name>, and change that`.
- `missing required setting "path" for Repo`, for a body that leaves out a field with no default whose type is not `T?`, a proc field included, at the constant's name. Hint: `add path "…"`, or `add on_done proc() { … }` for a proc field.
- `struct "Box" takes type parameters, which a settings body cannot give`, for a body whose header is a struct that takes type parameters, and `type alias "Pair" takes type parameters, which a settings body cannot give` for an alias that takes them. Hint: `write it as a literal with its types: NAME :: Box[…]{ … }`. A body's name is held to a constant's, `constant "ing_team" is not UPPER_SNAKE`.
- `a settings body is written at the top level only`, for `Team{ key "DEV" }` in a proc, a slot or any other expression, and for a local `NAME :: Team { … }` in a proc. Hint: `` write `Team{ key: "DEV", … }` ``, which names the struct as written, gives its first setting as a field, has `, …` only when more settings follow, and is `Team{ … }` when the first setting is not a single value. A local body whose header names no struct is that header's error instead, `"Stage" is an enum, not a struct` (§5.3).
- `cannot compare Repo with Other`. Hint: `compare values of one type`. A struct with a field that does not compare gives `Job values cannot be compared`, hint `compare their fields one by one`.
- `` trailing `,` in a one-line field list `` and `` missing trailing `,` in a multi-line field list ``, as for lists.

### 2.6 Optional types and nil

`nil` is the only absence, and only a `T?` holds it. A plain `T` is never `nil`, so a value of it needs no check.

- **Writing.** Any type `T` has an optional form `T?`: a parameter, a return value (one of several too), a struct field, a local, and a list or map item may be one. `T??` is an error. `?` binds to the nearest type, so `list[str]?` is an optional list and `list[str?]` a list of optional strings.
- **Fitting.** A `T` fits where a `T?` is expected; a `T?` does not fit where a `T` is. `nil` is a value only where a `T?` is expected (§1.7), so `x := nil` is an error: `nil` gives a local no type.
- **Using.** Reading a field of a `T?`, indexing or iterating it, calling it, passing it for a `T`, interpolating it, and using it as an operand or a condition are errors. Check it first, or give a fallback with `??` (§3.5).
- **Narrowing.** Inside `if x != nil { … }`, `x` is a `T`. So it is in the `else` of `if x == nil`, and in the rest of a block after `if x == nil { return }` or `{ fail(…) }` with no `else`, and in a `for` after `{ break }` or `{ continue }` (§4.7). The condition may combine checks with `&&`, `||`, `!` and parentheses: `x` is narrowed on the right of `x != nil && …`, and after `if a == nil || b == nil { return }`.
- Only a local or a parameter narrows, never a field path such as `a.b`: copy it into a local first. The exception is the `error` of a local or parameter that is an `afkd.Outcome`, whose fields are read-only: `outcome.error` narrows as `x` does, so `if outcome.error != nil { fail(outcome.error.message) }` checks. An item's `outcomes[0].error` does not: `outcomes[0]` is itself a `T?` (below), so read it into a local first. An `=` to the local, or a destructuring that assigns it, ends the narrowing from there on, and a `for` whose body assigns it anywhere has it un-narrowed in the whole loop. Writing a field through it, `x.f = v`, keeps it.
- **Reads that may be nil.** A map read `m["k"]` or `m[k]` is a `T?` for a map of `T`, whatever the map is: a local's, a parameter's, a literal's or a constant's, and a list read `xs[i]` is a `T?` for a list of `T`, `nil` for a negative index or one at or past `len(xs)` (§3.6). Copying a constant into a local changes the type of no read. `env.get(name)` is a `str?`: an unset variable is `nil`, and an empty one is `""`.
- **Keys checked at load.** A path of literal keys and literal indexes off a constant, `SITES["blog"]`, `shared.SITES["web-ui"]`, `REPO.labels["bug"]` or `PORTS[0]`, is still a `T?`, but its keys and indexes are checked at load, in code and in a setting as in a constant: a key the constant does not have is a load error, `constant map SITES has no key "shop"`, whose hint names the nearest key or lists them, and an index a constant list does not have is a load error, `index 5 is out of range for a list of 3 items`, whose hint gives its indexes, `its indexes are 0 to 2`. That holds on the left of `??` too, so the fallback after a key or an index the constant has is never taken. Parentheses do not change that. A computed key or index, one held in a name, and a read off a list or map literal or a copy of a constant in a local are read at run time, `nil` when missing.
- **Comparing.** A `T?` compares with `nil`, with a `T` and with another `T?`. `x == nil` with a plain `T` is an error, and so is `nil == nil`.
- **`nil` is absence only.** A `T?` says a value is not there, never that something failed. A failure is an error value (§2.9), or the `Err` of a result (§2.13).

<!-- validate: decl -->
```afk
Problem :: struct {
  reason: str,
  hint: str?,
}

check :: proc(path: str) -> int, Problem? {
  if !fs.is_file(path) {
    return 0, Problem{ reason: "missing: #{path}", hint: nil }
  }
  return 1, nil
}

report :: proc(path: str, name: str?) {
  n, problem := check(path)
  if problem != nil {
    fail(problem.reason)
  }
  label := name ?? "unnamed — 名前なし"
  branch := env.get("BRANCH")
  if branch == nil {
    return
  }
  $ echo #{int.to_str(n)} #{label} #{branch}
}
```

**Errors**

- `a type is optional once`, for `T??`. Hint: `` write `int?` ``.
- `expected str, found str?`. Its hint shows the check and the fallback: `maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …`. For a read that is not a name it is `m["k"] may be nil: give a fallback with m["k"] ?? …, or copy it into a local and check that: x := m["k"], then if x != nil { … }`.
- `expected str, found nil`. Its hint makes the place optional: `declare s: str? to take nil, then check it with if s != nil { … }`, or `make field path of Repo a str? to hold nil`.
- `cannot read .<field> of a <type>?, which may be nil`. Hint: `problem may be nil: check it first with if problem != nil { … problem.reason … }, or give a fallback: (problem ?? …).reason`. An error is read under its check, and an assignment has no fallback, so for `outcome.error.message` and for the target of `problem.reason = …` it is the check alone: `check it first: if outcome.error != nil { … outcome.error.message … }`. For a field path it is `copy it into a local and check that: x := a.b, then if x != nil { … }`.
- `cannot index a list[str]?, which may be nil`, and `cannot iterate …`, `cannot call on_fail, a proc(name: str)?, which may be nil`, `cannot order int?` and `cannot apply + to int? and int`, each with the check-or-fallback hint.
- `a condition is a bool, found bool?`. Hint: `flag may be nil: give a fallback, flag ?? false`.
- `<name> is a str, which is never nil`. Hint: `only a T? may be nil, and a str always holds a value: drop the comparison`.
- `nil compared with nil`. Hint: `compare a T? value with nil: if x != nil { … }`.
- `nil has no type of its own`, for `x := nil`. Hint: `x := takes its type from its value: start x from a T? (a T? parameter, a proc that returns T?, env.get(name), a map read m[k]), then check it with if x != nil { … } or read it with x ?? …`.

### 2.7 Proc types

```text
proc_type = 'proc' '(' [ param { ',' param } [ ',' ] ] ')' [ '->' ( '!' | type ) ]
param     = 'mut' identifier ':' type
          | [ '~' ] identifier ':' type [ '=' '_' ]
```

A proc type is the type of a proc value: a named proc used as a value, of the signature it declares. Declaring procs, and procs as values, is §6.4. A proc type returns one type, or `!`; only a proc type alias, whose whole value it is, takes a list of them, `returns` in §2.14 and §6.1.

- A proc type goes wherever a type does: a parameter, a return value, an annotated local, a struct field, a list or map item, a `T?`.
- Its parameters are written as a declaration's are (§6.2), with `= _` where a declaration has a default: `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`. `= _` says a call may leave the parameter out, not what it gets: the proc the value holds fills it with its own default. The `~` parameters come after the positional ones, and each required positional one before the defaulted ones.
- **A `mut` parameter** is the caller's variable (§6.2), and a proc type writes it as a declaration does, `mut` before the name: `proc(mut xs: list[str])`. It is positional and takes no `= _`. A call through a value of the type passes it a variable with `mut`, `record(mut notes, "x")` (§3.7), so the mark is part of the type: `proc(mut xs: list[str])` and `proc(xs: list[str])` are two types, and neither fits where the other is wanted.
- A positional parameter's name does not count, and a `~` one's does: `proc(dir: str) -> bool` and `proc(d: str) -> bool` are one type, and `proc(~pause: duration)` and `proc(~pace: duration)` are two. Two proc types are the same when their positional parameter types, in order, their `~` parameters, by name and type in any order, their `mut` and `= _` marks and their return types are.
- **What fits.** A proc fits a proc type when it is of the type but for its `= _` marks, and has a default for every parameter the type marks `= _`. A default the type does not mark is no misfit, since every call through the type passes that argument. So `retry` fits `proc(cmd: str, tries: int) -> bool` as well, and a value of a type that marks more fits a type that marks less. A proc or value without a default the type marks does not fit, nor does one with a parameter the type lacks, defaulted or not. A list of procs that mark different defaults is of the type that marks only what all of them do.
- A proc type's parameters follow §6.1's rule for a declaration's: `afk fmt` breaks a proc type that does not fit on its line into one parameter per line, each ending in `,`, while an alias keeps its type on its line (§2.14).
- A return arrow after a proc type belongs to it: `proc() -> proc(x: int) -> bool` returns a proc.
- `?` binds to the nearest type: `proc() -> bool?` returns a `bool?`, `proc()?` is an optional proc that returns nothing, and an optional proc that returns something is written `(proc() -> bool)?`. A type in parentheses is the type itself, and `afk fmt` drops parentheses that change nothing.
- **A nested proc type returns at most one type.** Written inside another type, a parameter list, a return list or a field, it takes only the one type after its own `->`: in `-> proc() -> int, str` the proc returns two values, a `proc() -> int` and a `str`, and in `f: proc(x: int) -> int, y: int` the parameter `y` follows `f`. A proc type that returns several values is named with an alias first, `Pair_Source :: proc() -> int, str` (§2.14), and written by that name. Each return type takes its own `?`: `-> int, list[str]?` makes only the second optional.
- A proc type may return `!`, as a proc does that never returns (§6.1): `proc(msg: str) -> !` is the type of §6.1's `die` as a value, and a call through a value of it is a call typed `!`. `!` is never optional, so `proc() -> !?` is an error, and an optional proc that returns `!` is `(proc() -> !)?`.
- A proc value is called as the proc it holds is, by position and by name (§3.7). It never compares and never interpolates; a `proc(…)?` compares with `nil` only.

```afk
Check :: struct {
  name: str,
  run: proc(dir: str) -> bool,
}

CHECKS :: [Check{ name: "lint", run: lint }, Check{ name: "test", run: run_tests }]

lint :: proc(dir: str) -> bool {
  match exec(["make", "-C", dir, "lint"]) {
    Ok(_) => true
    Err(_) => false
  }
}

run_tests :: proc(d: str) -> bool {
  match exec(["cargo", "test", "--manifest-path", "#{d}/Cargo.toml"], timeout=30m) {
    Ok(_) => true
    Err(_) => false
  }
}

run_all :: proc(dir: str, on_fail: proc(name: str)? = nil) {
  for c in CHECKS {
    if !c.run(dir) {
      if on_fail != nil { on_fail(c.name) }
      fail("#{c.name} failed in #{dir}")
    }
  }
}

note_all :: proc(dir: str, record: proc(mut notes: list[str], text: str)) {
  mut notes: list[str] = []
  record(mut notes, "checked #{dir} — 日本 ✓")
}
```

`run_tests` names its parameter `d`, and still fits `run`'s type. `note_all` passes its own local to the value it is given, as it passes it to a proc.

**Errors**

- `expected proc(b: int) -> bool, found proc(a: str) -> bool`, for a proc of another signature.
- `expected proc(c: str, t: int = _) -> bool, found proc(cmd: str, tries: int) -> bool`, for a proc without a default the type marks, with the note `strict has no default for tries` at the proc's parameter. Hint: `give tries a default, or write t: int in the type`, the parameter as the type writes it.
- `expected proc(xs: list[str]), found proc(mut xs: list[str])`, and the reverse, for a proc that marks its parameters `mut` otherwise than the type does, with the usual note where the parameter is declared.
- `a mut parameter is positional`, for `mut ~xs: list[str]` in a type or a declaration (§6.2). Hint: `drop the ~`.
- `a mut parameter takes no default`, for `mut xs: list[str] = _` in a type. Hint: `drop the default: mut xs: list[str]`.
- `a proc type marks a default with _, not a value`, for `tries: int = 3` in a type. Hint: `write tries: int = _`.
- `positional parameter cmd follows a named-only one`, in a type as in a declaration. Hint: `move cmd before the ~ parameters`.
- `required parameter cmd follows a defaulted one`, in a type. Hint: `move cmd before the defaulted parameters, or mark it = _`.
- `` expected `)`, found `,` ``, for `-> (int, str)`: parentheses hold one type, so a list in them is no return list. No hint.
- `a type is optional once`, for `(proc()?)?`. Hint: `` write `proc()?` ``.
- `expected proc(dir: str) -> bool, found nil`. Hint: `make local x a (proc(dir: str) -> bool)? to hold nil`.
- `proc(dir: str) -> bool values cannot be compared`. Hint: `a proc value is code, not data, so it never compares; a proc(…)? compares only with nil`.
- `cannot interpolate a proc(dir: str) -> bool`. Hint: `a proc value is code, not text: interpolate a name kept beside it`.

### 2.8 Runtime and agent types

The runtime's own values have types in `import "afkd"`, a webhook's request in `import "svc:webhook"`, a moment in time and a day of the week in `import "std:time"`, an answer to a request in `import "std:net"`, and each compiled-in agent kind's in its agent package, `import "ai:claude"` and `import "ai:codex"`.

| Type | Fields | Comes from |
| --- | --- | --- |
| `afkd.Run` | `id`, `scratch_dir`, `machine`, `service`, `instance` | a run's slots (§10.3) |
| `afkd.Outcome` | `duration`, `error` | every service's `on_fail` (§10.3), and a tracker's `on_done`, `on_park` and `on_fail` hooks (§11.9) |
| `afkd.Process_Result` | `stdout`, `stderr`, `duration` | the `Ok` of `sh`, `exec`, `git.fetch` and a `$` command used as a value (§4.10) |
| `afkd.Service` | `name` | `self` and a reference to a service |
| `afkd.Jail` | none | a reference to a jail |
| `afkd.Queue` | none | a reference to a queue |
| `afkd.Daemon` | none | `afkd.connect`, which names a daemon a daemon call reaches (§14.7) |
| `afkd.Scope` | `cleanup` | a withable's call, valid only directly after `with` (§4.12): a built-in's or a plugin's, or a config's own proc that returns one, building it with `afkd.Scope { cleanup: … }` (§14.6) |
| `webhook.Request` | `method`, `path`, `body`, `headers` | a webhook service's `on_run` |
| `time.Time` | none | `time.now`, `time.from_unix`, `time.today`, `time.add` and `time.parse` (§14.8) |
| `time.Weekday` | none | `time.weekday`, the enum of `Mon` to `Sun` a `daily` or `hourly` service's `day` takes (§11.3): `time.Weekday.Fri`, or `Fri` where the type is known |
| `net.Http_Response` | `status`, `headers`, `body` | `net.http_get`, `net.http_post` and `net.http_request` (§14.17), and the `Ok` answer of `test.fake_http` in a test (§14.28) |
| `fs.Stat` | `size`, `modified`, `changed`, `is_file`, `is_dir`, `is_link` | `fs.stat` (§14.3) |
| `claude.Agent`, `claude.Session` | `cost`, `turns`, `duration` | a reference to a claude agent, and `claude.session` (§7.5) |
| `codex.Agent`, `codex.Session` | `turns`, `duration` | a reference to a codex agent, and `codex.session` |
| `claude.Effort`, `codex.Effort` | none | the enum of the kind's `effort` words (§7.2): `claude.Effort.High`, or `High` where the type is known |
| `<leaf>.Agent` | `duration` | an agent of a plugin's main worker kind; `<leaf>.<Kind>_Agent` for its other kinds |
| `<leaf>.Reply` | `value`, and the fields the plugin declares | the `Ok` of a call to such an agent, when its manifest declares reply fields; `<leaf>.<Kind>_Reply` for its other kinds (§7.4) |

An agent's and a session's fields are what its sends have spent this run, summed (§7.4). A call to an agent or a session returns a `result[T, claude.Error]`, `result[T, codex.Error]` for codex, read with `match`, or with `ok(…) ??` to drop the error (§7.3).

An agent and a session take no reply type, for `codex` alike: `claude.Agent` and `claude.Session` are written plain, whatever their calls reply with. A reply type is written in one place only, at the call, `ask a[list[Bad_File]](…)` (§7.3), and a call without brackets replies with text. An agent made by a block, by a local's call or by `claude.session` is one type for all of them, so a proc that takes a `claude.Agent` takes any agent of the kind, and each of its calls decodes into its own type. `claude.Agent?` is an optional one.

<!-- validate: decl -->
```afk
Bad_File :: struct { path: str, reason: str }

finder :: agent(claude) { model "sonnet" }

review :: proc(a: claude.Agent) -> int {
  len(ok(ask a[list[Bad_File]]("Find every invalid file in the dir — 無効なファイル")) ?? [])
}

follow_up :: proc() -> claude.Session {
  claude.session(finder, key="files")
}
```

A call that runs a program returns a `result[afkd.Process_Result, afkd.Process_Error]`: `Ok` when the program exited 0, and `Err` when it did not or could not run (§2.9). Either side tells how it ran:

- `stdout` and `stderr` are the program's output, empty when the call did not capture it.
- `duration` is the call's wall time.

The `Err`'s `afkd.Process_Error` tells why as well:

- `message` says why the call failed, such as `exit status 1` or `timed out after 10m`.
- `code` is the exit status: `127` for a program that does not exist and `126` for a file that is not executable, as the shell reports them, and `-1` when there is none, after a timeout or a signal.

The other rules:

- Every type in the table but `afkd.Scope` is an ordinary type: a parameter, a return value, a struct field, a list or map item, a `T?` and a local may each be one, and it is copied like every value. `afkd.Scope` is none of them but one: a declared proc's only return type may be it (§5.1), and a call of that proc stands only directly after `with`.
- No literal builds one but `afkd.Scope { cleanup: … }`, which only a proc that returns an `afkd.Scope` gives (§14.6): the other values come from slot parameters and calls. Their fields are read-only.
- An outcome has no `ok`: a failure is its `error`, `nil` when it worked, so `outcome.error != nil` tests a failure and `outcome.error == nil` a success. A process result has no `ok` and no `error`: it is what worked, and its call's result is matched (§4.14).
- There is no subtyping: a `codex.Agent` does not fit a `claude.Agent`, nor a `codex.Session` a `claude.Session`, nor a `codex.Effort` a `claude.Effort`. There is no kind-neutral agent type, so a parameter that takes an agent names its kind.
- An `afkd.Daemon` is a handle, as a session is (§7.5): copies name one daemon, two are `==` when they were named alike, and it does not interpolate. Its password shows in no message, trace or log.
- `claude.Effort` and `codex.Effort` are enums (§2.4) whose members are their kind's `effort` words, so a local, a field or a parameter may hold one, `effort: claude.Effort = High`, and pass it to the call that makes an agent (§7.2). A plugin worker kind has no `Effort`.
- `time.Weekday` is an enum (§2.4) of `Mon`, `Tue`, `Wed`, `Thu`, `Fri`, `Sat` and `Sun`, Monday first, so a local, a field, a parameter or a constant may hold one, `PAYDAY :: time.Weekday.Fri`, set a `day` with it and compare it with `==` against what `time.weekday` reads (§14.8).

<!-- validate: decl -->
```afk
Ran :: struct {
  result: result[afkd.Process_Result, afkd.Process_Error],
  replies: list[result[str, claude.Error]],
  last: result[str, codex.Error]?,
}

check :: proc(r: result[afkd.Process_Result, afkd.Process_Error]) -> bool {
  match r {
    Ok(_) => true
    Err(e) => {
      $ ./notify.sh #{e.message}
      false
    }
  }
}

spent :: proc(a: claude.Agent) -> float {
  a.cost
}
```

**Errors**

- `afkd.Scope cannot be a parameter or return type`, for a parameter, a return type that is not a declared proc's only one, such as `-> int, afkd.Scope` or `-> list[afkd.Scope]`, and an inline proc's return; and `afkd.Scope cannot be a struct field's type`. Hint: `an afkd.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }`.
- `an afkd.Scope is valid only directly after with`, for a proc that returns an `afkd.Scope` named as a value, as `f := mongo`, `fn.partial(mongo, port=1)` or `list.map(ports, mongo)`. Hint: `call mongo there: with mongo(…) { … }`; and for an `afkd.Scope { … }` literal anywhere but as the value a proc that returns an `afkd.Scope` gives, hint `give it as the value of a proc that returns afkd.Scope, and call that proc after with` (§14.6).
- `an afkd.Run cannot be built from a literal`. Hint: `built-in values come from slot parameters and calls`.
- `fields of afkd.Process_Result are read-only`. Hint: `copy the field into a local with mut name := …`.
- `afkd.Outcome has no field "ok"`. Hint, with the value as written: `a failure is its error, nil when it worked: test outcome.error != nil, or outcome.error == nil for a success`.
- `result[afkd.Process_Result, afkd.Process_Error] has no field "error"`, read off a program's result, and so for `code`. Hint, with the value as written: `the Err carries the failure: match r { Ok(p) => …; Err(e) => … e.message … }`, `e.code` for `code`.
- `result[afkd.Process_Result, afkd.Process_Error] has no field "stdout"`, and so for `stderr` and `duration`. Hint: `read it off either side: match r { Ok(p) => … p.stdout …; Err(e) => … e.stdout … }`.
- `afkd.Process_Result has no field "code"`, and so for `ok`, `error` and `message`, read off what worked. Hint: `it is what worked: the failure is its call's Err, as in Err(e) => … e.code …`, `e.message` for the others.
- `afkd.Process_Result has no field "<field>"`. Hint: `its fields are stdout, stderr and duration`. For an `afkd.Process_Error`: `its fields are message, code, stdout, stderr and duration`.
- `codex.Agent has no field "cost"`, and `codex.Session has no field "cost"`. Hint: `its fields are turns and duration`; for a plugin's agent, `its only field is duration`; `did you mean "cost"?` for a near name (§7.4).
- `expected claude.Agent, found codex.Agent`, and `expected claude.Effort, found codex.Effort`.
- `claude.Agent takes no reply type`, for `claude.Agent[list[Bad_File]]`, with any number of types in the brackets, and `claude.Session takes no reply type` for a session; a plugin's own, `echoer.Agent[T]` or `kanban.Fast_Agent[T]`, the same with its name. Hint: `write claude.Agent`, the name as written. It is read as the plain type, so nothing else is reported for it.
- `a reply type is named at the call`, from the `->` to the type's end, for a reply type after an arrow, such as `claude.Agent -> list[Bad_File]`. Hint, with the name as written: `write claude.Agent`. It is read as the plain type.
- `afkd.Run takes no type in brackets`, for brackets after any other type that takes none, such as `afkd.Run[int]`, a struct that takes no type parameters or `claude.Error[int]`, with the type's name as written. Hint: `drop the brackets and their type`.
- `unknown type "claude.Reply"`, as a call's reply is its result's `T` (§7.3). Hint: `the ai:claude types are claude.Agent, claude.Session, claude.Error, claude.Effort`.

- `afkd.Process_Result values cannot be compared`. Hint: `compare their fields one by one`.

### 2.9 Error types

A call that can fail returns its failure as a value, in a `result[T, E]` (§2.13): `Ok` of what it gives, or `Err` of its package's error. One that gives nothing returns a `result[nil, E]`, `Ok()` when it worked. An agent call is one of these, its kind's error in the `Err` (§7.3), and so is a plugin's action (§13.5). So is a call that runs a program: `Ok` of an `afkd.Process_Result` when it exited 0, `Err` of an `afkd.Process_Error` when it did not, both with its output (§2.8). Only a tracker hook's `afkd.Outcome` carries its failure as its `error`, an `afkd.Error?`.

| Type | Fields | Returned by |
| --- | --- | --- |
| `fs.Error` | `message`, `path` | the `Err` of `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat` and `fs.sha256`, and of the writes, `fs.make_dir`, `fs.write_file`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` |
| `git.Error` | `message` | the `Err` of the `git` reads and writes |
| `afkd.Daemon_Error` | `message`, `service` | the `Err` of every `afkd.*` call |
| `time.Error` | `message` | the `Err` of `time.parse` |
| `int.Error` | `message` | the `Err` of `int.from_str` |
| `float.Error` | `message` | the `Err` of `float.from_str` |
| `bool.Error` | `message` | the `Err` of `bool.from_str` |
| `json.Error` | `message`, `path` | the `Err` of `json.decode` |
| `re.Error` | `message` | the `Err` of `re.match`, `re.find_all` and `re.replace` |
| `csv.Error` | `message`, `line`, `column` | the `Err` of `csv.decode` and `csv.decode_rows` |
| `net.Http_Error` | `message` | the `Err` of `net.http_get`, `net.http_post` and `net.http_request` |
| `<leaf>.Error` | `message` | the `Err` of every action of a plugin, such as `kanban.Error`, and of a call to an agent of the plugin's worker kinds |
| `afkd.Process_Error` | `message`, `code`, `stdout`, `stderr`, `duration` | the `Err` of `sh`, `exec`, `git.fetch` and a `$` command used as a value |
| `afkd.Error` | `message` | the `error` of an `afkd.Outcome` |
| `claude.Error`, `codex.Error` | `message` | the `Err` of a call to a claude or a codex agent or session |

- `message` is why the call failed, in words. `path` is a file's path as the call was given it for `fs`, and for `json` the place where the text falls short of `json.decode`'s type (§14.10). `service` names the service an `afkd` call named, and is `""` for a call that names none. `code` is the program's exit status, an int, and `stdout`, `stderr` and `duration` are what it gave before it failed, as an `afkd.Process_Result`'s are (§2.8). `line` and `column` are ints from 1, where the text a `csv` decoder read stops being CSV (§14.16). Every other field is a `str`.
- An outcome's `error` is an `afkd.Error?`, tested against `nil`, which narrows it read off a local (§2.6), as an `E?` a config holds of its own is.
- An `Err`'s error is read with `match` (§4.14). An error has no `ok`, only an `afkd.Process_Error` has a `duration`, it never compares with another error, it does not interpolate (write `#{err.message}`), and no literal builds one, but the brace literal in `test.fake_sh`'s `answer`, `Err({ code: 2, message: "no rule" })`, which builds an `afkd.Process_Error` there and nowhere else, and the one in `test.fake_http`'s `answer`, `Err({ message: "refused" })`, which builds a `net.Http_Error` there and nowhere else (§14.28).
- An error type is an ordinary type, as §2.8's are: a parameter, a return value, a field, a `T?`.
- When a failure ends the run, and when it does not, is §4.13.

<!-- validate: steps -->
```afk
match fs.make_dir("cache/日本", parents=true) {
  Ok() => {}
  Err(err) => fail("cannot make #{err.path}: #{err.message}")
}
text := fs.read_file("notes/今日.md") |> ok ?? "0"
match text |> int.from_str {
  Ok(n) => $ echo #{int.to_str(n)}
  Err(parse_err) => $ echo "not a number: #{parse_err.message}"
}
```

**Errors**

- `result[nil, fs.Error] values cannot be compared`, for `err != nil` on a call's result, such as `err := fs.make_dir(p)`. Hint: `read a result with match, or drop the error where it shows: ok(err) ?? …`, with the value as written.
- `result[nil, fs.Error] has no field "message"`, and so for `path` and `ok`, read off a call's result. Hint: `read the error with match: match err { Ok() => { }; Err(e) => … }`.
- `fs.Error? has no field "ok"`, for an `fs.Error?` a config holds of its own. Hint, for a local `err`: `an optional error is nil or the error itself: test err != nil, and read err.message there`. For a field path it adds the local: `an optional error is nil or the error itself: copy it into a local, err := t.last, then test err != nil, and read err.message there`.
- `fs.Error has no field "<field>"`. Hint: `its fields are message and path`.
- `fs.Error? values cannot be compared`. Hint: `an error compares only with nil: err != nil`. For an `fs.Error` that is not optional, as an `Err` binds it: `fs.Error values cannot be compared`, hint `an error never compares: compare its fields, as in e.message`.
- `a condition is a bool, found result[nil, kanban.Error]`. Hint: `match it: match moved { Ok() => …; Err(e) => … }`. For a `kanban.Error?` it is `found kanban.Error?`, hint `compare it with nil: moved != nil`.
- `cannot interpolate an fs.Error`. Hint: `interpolate one of its fields: #{err.<field>}`. Before the check it is `cannot interpolate an fs.Error?`, hint `err may be nil: check it first, then read a field: if err != nil { … #{err.message} … }`.
- `unknown type "fs.Eror"`. Hint: `did you mean "fs.Error"?`.
- `unknown type "afkd.Result"`. Hint: `write result[T, E], as in result[str, fs.Error]`.

### 2.10 Plugin handle types

A handle is an item a plugin hands over, such as a tracker's card. Its type is declared in the plugin's manifest, never in a config, and is named under the plugin's leaf: `kanban.Card`. Handle types are cased as a type (§1.5): `Card` and `Pull_Request`, and `Http_request` and `HTTPRequest` too.

- A handle has the read-only fields its manifest declares, each of its declared type, and every handle has `id`, the plugin's own id for the item, and `key`, the key afkd holds it under.
- A handle carries the values the plugin sent when it handed the item over, fixed for the run. A field its manifest types `T?` reads `nil` when the plugin sent `null`, and narrows as any `T?` does once copied into a local (§7.4); a field typed `time` is a `time.Time`.
- Handles are passed, returned, stored in locals, struct fields, lists and maps, and compared: `==` is true when two name the same item, one plugin's under one handle type and one `key`. Their other fields, `id` among them, are not compared, so a handle read again after a change equals the one claimed, and `list.contains` finds it.
- No literal builds a handle: it arrives as a slot parameter or from an action.
- A plugin's actions take the handle they act on as an argument: `kanban.move_to(card, "Review", at=Top)`. A parameter typed `kanban.Card?` takes a card or `nil`.
- A handle does not interpolate; interpolate a field, `#{card.title}`.

```afk
import "std:list"

import "@acme/kanban"

triage :: service(kanban) {
  board     "Engineering — エンジニアリング"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Inbox — 受信箱"

  on_run proc(_run, card) {
    if card.labels |> list.contains("bug") {
      note(card, "Triaged as a bug: #{card.title}")
    }
    $ ./triage --card #{card.key} --url #{card.url}
  }
}

note :: proc(card: kanban.Card, text: str) {
  match kanban.comment(card, text) {
    Ok() => {}
    Err(err) => fail(err.message)
  }
}
```

**Errors**

- `a kanban.Card cannot be built from a literal`. Hint: `a handle comes from a slot parameter or a plugin action`.
- `expected kanban.Pull_Request, found kanban.Card`.
- `fields of kanban.Card are read-only`. Hint: `copy the field into a local with mut name := …`.
- `kanban.Card has no field "<field>"`. Hint: `did you mean "title"?`, or `its fields are id, key, title and url`.
- `cannot interpolate a kanban.Card`. Hint: `interpolate one of its fields: #{card.<field>}`.
- `plugin kanban has no handle type "<name>"`. Hint: `did you mean "kanban.Card"?`, or a list of the plugin's types.
- Fails the run when code reads a declared field the plugin did not send, naming the plugin and the field.

### 2.11 Inference and annotation

- A constant takes the type of its value and is never annotated.
- A local takes the type of its value, `name := value`, or carries an annotation, `name: T = value`, which its value must fit (§4.3). An annotation is how a local holds a type its value does not show: `hint: str? = nil`, `items: list[str] = [ ]`.
- A parameter has a type, a default, or both: `tries: int`, `tries := 3`, `tries: int = 3`. An enum parameter's default and an optional parameter need the annotation: `target: Target = Staging`, `hint: str? = nil`.
- A proc that returns a value declares `-> T`, or `-> A, B` for several (§6.1).
- An empty list or map literal takes its item type from where it stands (§2.3).
- `afk fmt` keeps a local's annotation as written.

<!-- validate: steps -->
```afk
tries := 3
ratio: float = 1.5
items: list[str] = []
seen: map[str, int] = {}
maybe: str? = nil
reply: result[str, claude.Error] = ask reviewer("Review the diff — 差分を確認して")
match reply {
  Ok(_) => {}
  Err(e) => fail(e.message)
}
$ echo #{int.to_str(tries)} #{float.to_str(ratio)} #{int.to_str(len(items))} #{int.to_str(len(seen))} #{maybe ?? "none"}
```

**Errors**

- `parameter <name> needs a type or a default`, as in ``parameter `a` needs a type or a default``, with the note `only a slot written in place takes its parameters' types from its kind or its struct` (§10.3). Hint: ``write `a: T`, `a := default` or `a: T = default` ``.
- `expected float, found int`, with a note at the local's declaration. Hint: `write 1.0`.
- `` expected `=` and the local's value, found a line break ``, for `name: T` alone. Hint: ``a local needs a value: write `name: T = value` ``.
- `cannot infer the item type of an empty list` (§2.3).

### 2.12 Value semantics

Every value is copied on assignment and on every call. Nothing is shared between two names, not even through a `mut` parameter: the call copies the caller's variable in, and when it returns copies the parameter's final value out to it.

- A proc changes its caller's variable only through a parameter declared `mut` (§6.2), and the caller writes `mut` before the argument, `push(mut problems, "x")` (§3.7). A parameter that is not `mut` holds a copy; to change it, copy it into a local, `mut t := tries`, and change that.
- A name is immutable unless it is declared `mut`, and `mut` covers the whole value: through a `mut` name its fields and items change too, at any depth (§4.3).
- A collection changes only through the `mut` name that holds it: `m["k"] = v`, `xs[0] = v`, `list.push(mut xs, item)` (§14.24), `map.delete(mut m, "k")` (§4.4). A collection a call returns is a copy that no name holds, so it cannot be changed in place.
- A constant never changes; copy it into a local to change the copy.
- Handles and sessions are values too, but a copy names the same item or conversation as the original.

<!-- validate: steps -->
```afk
sites := ["blog", "web-ui"]
mut mirror := sites
list.push(mut mirror, "日本語サイト")
mut ports := { blog: 8789 }
ports["web-ui"] = 8788
map.delete(mut ports, "blog")
$ echo #{int.to_str(len(sites))} #{int.to_str(len(mirror))} #{int.to_str(len(ports))}
```

The `$` line prints `2 3 1`.

**Errors**

- `cannot assign to this expression`, for a write into a value no name holds. Hint: ``assign to a local, or into its fields, keys and indexes: `s.field = v`, `m["k"] = v`, `xs[i] = v` ``.
- `cannot assign to constant "<name>"`. Hint: `constants are immutable; copy it into a local with mut copy := <name>, and change that`.
- `` `<name>` is not mut ``, for a change to a name that is not declared `mut` (§4.4).

### 2.13 Results

```text
result_type = 'result' '[' ( type | 'nil' | '_' ) ',' type ']'
result      = ( 'Ok' | 'Err' ) '(' expr ')'
```

A `result[T, E]` holds either a `T`, built by `Ok(value)`, or an `E`, built by `Err(error)`. `E` may be any type: a `str`, a package's error type such as `fs.Error`, a struct. A result is the built-in enum of two members that carry values, `Ok(T)` and `Err(E)`, written and matched as every member is (§2.4).

- A result is a type as `list[T]` is: a parameter, a return value, a struct field, a local, a list or map item and a `T?` may each be one.
- `Ok(…)` and `Err(…)` are written bare where a result is expected, and take their other type from where they stand: a typed local, a `return`, an argument by position or by name, a parameter's or a field's default, a field, a list item or a map's value whose type is known, a match arm's pattern. There they are that result's members before any name of their spelling, a struct `Ok` included. A constant, a default and a setting hold a result through a proc they call at load, `PORT :: parse_port("443")`, since `Ok(…)` is no load-time value. With nothing to say the type, `x := Ok(3)` is an unknown name whose hint types the local.
- Each carries one value, positional and without a name, but the `Ok` of a `result[nil, E]`, which carries none. `Ok` written alone, where a result is expected, is an error, as a member that carries values is without them.
- A result that has no value to give, as a call that acts and gives nothing back (§2.9), is a `result[nil, E]`: `nil` is its value type, and it carries no value. It is built with `Ok()` and read with `Ok()`, where `Ok(nil)`, `Ok(_)` and a bare `Ok` are errors. `Ok()` on a result of any other value is an error too. `nil` is a type only there: a parameter, a field, a list item or a result's `E` of type `nil` is an error.
- A proc that only looks at a result's error writes `_` for its value: `res: result[_, fs.Error]` takes any `result[X, fs.Error]`, `result[nil, fs.Error]` from `fs.write_file(…)` and `result[str, fs.Error]` from `fs.read_file(…)` alike, so `nil` never has to stand as a type argument. In the body such a result is read only by its error: `Ok(_)` and `Err(e)` match it, and it may be passed on to another `result[_, fs.Error]` parameter. Naming the value, `Ok(x)`, a literal in `Ok(…)`, `res ?? …` and `ok(res)` are errors, and passing it where a `result[str, fs.Error]` is wanted is an ordinary mismatch. `_` is a type only as a result's value at the top of a proc parameter's own type, a `result[_, E]?` included: a return, a local, a field, an alias, `list[_]`, `result[T, _]`, a proc type's parameter and a type in brackets are errors.
- A result is read with `match` (§4.14), which runs the arm of the case it holds, or with `ok(r) ??` (§3.5), which gives the `Ok` value or the fallback on `Err` and drops the error where it shows. `result.is_ok` and `result.is_err` (§14.26) give whether it holds an `Ok` or an `Err`, as a `bool`.
- A result has no fields, never compares, not even with `nil`, does not interpolate, is not a condition, and is never the left side of `??`: `ok(r)` is its `Ok` value or `nil`, a `T?`.
- `ok(r: result[T, E]) -> T?` is a prelude function (§1.6, §14.2): the `Ok` value of `r`, or `nil` on `Err`. Of a `result[str?, E]` it is a `str?`, as `ok(git.current_branch())` is.
- `result` is a type word, as `list` is, and not reserved, so a local may be named `result`. It stays the type where a type is written in a file that imports `std:result`, as `list` does beside `std:list` (§14.26).

<!-- validate: decl -->
```afk
Lookup :: struct {
  name: str,
  lane: result[int, str],
}

lane_of :: proc(name: str) -> result[int, str] {
  if name == "ops" {
    return Ok(1)
  }
  Err("no lane named #{name}")
}

route :: proc(name: str) {
  match lane_of(name) {
    Ok(lane) => io.println("#{name} runs on lane #{int.to_str(lane)}")
    Err(e) => io.println("✗ #{e} — 日本")
  }
  fallback := lane_of(name) |> ok ?? 0
  pending := Lookup{ name, lane: Err("not looked up yet") }
  io.println("#{int.to_str(fallback)} #{pending.name}")
}

check_file_result :: proc(path: str, res: result[_, fs.Error]) {
  match res {
    Ok(_) => io.println("✓ #{path}")
    Err(e) => io.println("✗ #{path}: #{e.message}")
  }
}

check_files :: proc(dir: str) {
  path := "#{dir}/メモ.txt"
  check_file_result(path, fs.write_file(path, "こんにちは"))
  check_file_result(path, fs.read_file(path))
}
```

**Errors**

- `unknown name "Ok"`, and `unknown name "Err"`, where no result is expected: `x := Ok(3)` or `_ = Err(e)`. Hint, at a `:=`: `type the local: x: result[int, …] = Ok(3)`, or `type the local: x: result[…, str] = Err("bad")`, the argument's type on its own side and `…` on the other; elsewhere: `a result is built where one is expected: a return, a typed local or an argument`. Where another type is expected, `n: int = Ok(3)`, the error carries the note `an int is expected here`.
- `Ok takes 1 value, found 2`, and `Err takes 1 value, found 0`, for any other count, and `Ok takes 1 value, found 0` for `Ok()` where the result's value is not `nil`. Hint: `write Ok(value)`, or `write Err(error)`.
- `result[nil, str].Ok takes no values`, for `Ok(nil)` or `Ok(value)` where a result of `nil` is expected. Hint: `write Ok()`.
- `the values a member carries have no names`, for `Ok(value=3)`. Hint: `drop the names: Ok(3)`.
- `result[int, str].Ok takes 1 value`, for `Ok` or `Err` alone where a result is expected. Hint: `write Ok(…) with a value for each of Ok(int)`, the type the member carries. For a result of `nil` it is `result[nil, str].Ok is written Ok()`, hint `a result that gives nothing carries no value: write Ok()`.
- `` `nil` is a type only as a result's value type ``, for `nil` written as a type anywhere else, as in `last: nil` or `result[str, nil]`. Hint: `a call that gives nothing returns result[nil, E], as in result[nil, fs.Error]`.
- `` `_` stands only for a result's value in a parameter's type ``, for `_` written as a type anywhere else, as in a return, `last: _` or `list[_]`. Hint: ``write the type itself; a parameter that reads only a result's error takes any value as res: result[_, E]``.
- `the value of result[_, fs.Error] is never read`, for `Ok(x)` or `Ok("x")` that names the value of a `result[_, E]`, with the hint `write Ok(_)`, and for `res ?? …` and `ok(res)`, with the hint `write Ok(_): match res { Ok(_) => …; Err(e) => … }`, the result as written.
- `Low is not a pattern of a result[int, str]`, for a member's name that is neither `Ok` nor `Err` as a pattern of a result, and for any name before a `(` that is not. A name alone, as `Okk`, that is no member of any enum the file sees is this error above the last arm. In the last arm it binds the whole value (§4.14), and a name that binds must be lower_snake, so `Okk` there is `local "Okk" is not lower_snake` and a misspelled member is still an error. Hint: `its patterns are Ok(…), Err(…) and _`.
- `<type> has no field "value"`, as in `result[int, str] has no field "value"`. Hint: `read the value with match: match r { Ok(v) => …; Err(e) => … }, or drop the error where it shows: ok(r) ?? …`, with the result as written. Any other field: `read the error with match: match r { Ok(v) => …; Err(e) => … }`, but on a `result[_, E]` the arm is `Ok(_) => …` and the `ok(r) ??` alternative is left out, as `Ok() => …` stands for a `result[nil, E]`, and `cost`, `turns` and `duration` on an agent call's result: `read cost off the agent, which sums its sends this run: <agent>.cost` (§7.4).

- `<type> values cannot be compared`, for `==`, `!=` and a comparison with `nil`. Hint: `read a result with match, or drop the error where it shows: ok(r) ?? …`, with the value as written.
- `cannot interpolate <type>`, as in `cannot interpolate a result[int, str]`. Hint: `match it first, then interpolate the value`.
- `a condition is a bool, found <type>`. Hint: `read it with match, or drop the error where it shows: ok(r) ?? …`.
- `?? takes a T?, found <type>`, for a result on the left of `??` (§3.5). Hint: `read the error with match: match r { Ok(v) => …; Err(e) => … }, or drop it where it shows: ok(r) ?? …`, with the left side as written.
- `expected a result, found <type>`, for an argument of `ok` that is no result. A `T?` gets the hint a `T?` argument does anywhere.
- `the <type> that <callee> returns is never used`, for a call that returns a result on its own: a load error (§4.2). Hint: `match it, as in match lane_of(…) { Ok(v) => …; Err(e) => … }, or drop it with _ = lane_of(…)`, the arm's `…` written `fail(e.message)` when `E` is an error type.

### 2.14 Aliases

```text
alias      = identifier [ '[' identifier { ',' identifier } ']' ] '::' ( type | proc_alias )
proc_alias = 'proc' '(' [ param { ',' param } [ ',' ] ] ')' [ '->' returns ]
returns    = '!' | type { ',' type }
```

An alias is a second name for a type: `Name :: type` names exactly the type written, with no new word and no new type. A type written out in full in every parameter, field and list that holds one is written once. `Name[T] :: type` takes type parameters, and written with its types it names the type with them in place.

<!-- validate: decl -->
```afk
/// One step of a check: a command, tried until it passes.
Step   :: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool
Paths  :: list[str]
Owners :: map[str, str]?

retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

Check :: struct {
  name: str,
  step: Step,
}

run_all :: proc(checks: list[Check], dirs: Paths) {
  for c in checks {
    for dir in dirs {
      if !c.step("make -C #{dir} #{c.name}") {
        fail("#{c.name} failed in #{dir}")
      }
    }
  }
}

CHECKS :: [Check{ name: "lint", step: retry }]
```

- **Which `::` declares one.** A name cased as a type (§1.5) with a type after `::` declares an alias, at the top level or in a block as a local definition (§5.4). What follows `::` is told by its spelling: a type that ends the line and whose name, if it is one, reads as a type's, a capital first and a lower-case letter in it. So `Step :: shared.Step` and `Paths :: list[str]` name types, while `Step :: retry`, `Step :: MAX` and `Step :: Verdict.Approved` are values, constants out of case. A name a constant may have too, a lone capital such as `A`, names a type only where no value is written so: `A :: list[A]` and `A :: B?` are aliases, and `A :: B` is a constant.
- **A proc type with no block.** After `::`, `proc(…)` declares a proc when its block opens on the header's line (§6.1), and a type when the line ends first, whatever the name's case. An alias of a proc type is the one place a proc type returns a list: it runs to the end of the line, `Pair_Source :: proc() -> int, str` names a proc that returns an `int` and a `str` (§6.1). Written anywhere else, a proc type returns one type (§2.7), so a proc type of several values is named by an alias.
- **What it names.** Any type a parameter takes: a primitive, a `list`, `map` or `result`, a `T?`, a proc type, a struct, an enum, an `afkd` or agent type such as `afkd.Run` or `claude.Agent`, a plugin's handle type, another package's type, `shared.Step`, or another alias. It is judged as the type written out: a handle type its plugin does not declare is the error a parameter's would be (§2.10), and `afkd.Scope`, valid only after `with`, cannot be aliased.
- **The same type.** An alias is the type it names: a value of the one is a value of the other everywhere, in both directions. `retry` fits `Step` as it fits the type written out, and a `list[str]` fits `Paths`, a `Paths` a `list[str]`. An alias goes wherever a type is written: a parameter, a return, an annotated local, a struct field, a list or map item, a `T?`, a proc type, `json.decode`'s type, `json.decode[Paths](text)` (§14.10), and a call's reply type, `ask critic[Verdict](…)` (§7.4).
- **Structs and enums.** An alias of a struct or an enum builds and names it as the type does: with `Job :: Check`, `Job{ name: "lint", step: retry }` builds a `Check`, and with `Mood :: Verdict`, `Mood.Approved` is `Verdict.Approved`.
- **A proc field.** A struct field typed by an alias of a proc type holds a proc value, as a field written `name: proc(…)` does (§2.5).
- **Type parameters.** An alias takes them in brackets on its name, `Slot[T] :: Box[T]`, as a struct does (§2.5), each named as a type is and used anywhere in its type, and is then written with its types wherever a type is written: `Slot[int]` is `Box[int]`, `Swap[A, B] :: Pair[B, A]` reorders a struct's types and `Parsed[T] :: result[T, json.Error]` fills in one of `result`'s. An alias with no brackets on its name names one whole type, so a generic struct in it is written with all its types, `Ints :: Box[int]`, and brackets after it hold no types; an alias of an agent or session type, `Bot :: claude.Agent`, takes none either, and `Bot[Verdict]` is the error `Bot takes no reply type` (§2.8). A literal through an alias of a generic struct builds the struct: `Ints{ value: 1, seen: [ ] }` with the types the alias names, and `Slot{ … }` reading the alias's own types from brackets after its name, then the type expected, then the struct's fields, so with `Dup[T] :: Pair[T, T]`, `Dup{ first: 1, second: 2 }` is a `Pair[int, int]`. `Id[T] :: T` names its type parameter alone. One with type parameters is declared at the top level.
- **Bounded.** An alias's type, and the type an alias with type parameters makes with the types it is given, is made of at most 256 types (§6.7), so a chain of aliases whose type doubles at each step is an error once, where it first passes that, and every alias that names it is unknown. A deep type written through an alias loads as it does written out.
- **Not a value.** An alias is a type, so it is never read as a value, called or assigned.
- **Messages.** A mismatch names the type its place wants the way the code wrote it, the alias where an alias was written: a parameter's, a return's, a struct field's, an annotated local's or a parameter default's, `expected Step`, `expected list[Step]` or `expected proc(dir: Paths) -> bool`. Under the note that says where the place is declared comes one note for each alias the type names, in the order written, that writes out the type it stands for and where it is declared. The found type is the value's, which names no alias. A struct literal and an enum member written through an alias name it the same way, with its note: `Pal is missing field "x"`, `Mood has no member "Maybe"`, `Mood.Failed takes 1 value`. An alias with type parameters is named as written, `expected Slot[int]`, with the note `Slot[T] is Box[T] (daemon.afk:4)`.
- **Descriptions.** `///` lines above an alias are its description (§1.2). A typed reply's schema carries it at each place written as the alias, or as the alias with its types: the reply type itself, a struct field's type, a list's or map's item, and under `?` (§7.4).
- **No cycles.** An alias that reaches itself through the aliases its type names, `A :: list[A]`, or `Left :: Right` with `Right :: Left`, is an error. A struct or an enum ends the chain, so a struct may hold itself through an alias: `Tree :: struct { kids: Kids }` with `Kids :: list[Tree]` loads.
- **Packages.** An alias is a top-level name of its package, reached from another as `shared.Step`, as a struct is (§12.6).
- **Formatting.** `afk fmt` keeps an alias on its line, however long, and lines up the `::` of consecutive aliases and constants, counting an alias's brackets.

```text
daemon.afk:16:21: error: expected Step, found proc(cmd: str) -> bool
    done := run_one(strict)
                    ^^^^^^
  note: parameter step of run_one is declared here (daemon.afk:10)
  note: Step is proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool (daemon.afk:4)
```

**Errors**

- `constant "Again" is not UPPER_SNAKE`, for an `Ada_Case` name with a value after `::`, and `proc "step" has no block`, for a `lower_snake` name with a proc type and no block (§1.5).
- `type alias "HTTP_REQUEST" is not cased as a type`, and `"list" is a global type and cannot be declared` (§1.5).
- `alias cycle: Left -> Right -> Left`, at the chain's first alias in source order, and `alias cycle: A -> A` for `A :: list[A]` and `alias cycle: Loop -> Loop` for `Loop[T] :: list[Loop[T]]`. Hint: `an alias names a type that already exists; declare a struct for a type that holds itself`.
- `afkd.Scope cannot be named by a type alias`. Hint: `an afkd.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }`.
- `plugin kanban has no handle type "Nope"`, for `Nope :: kanban.Nope`, with a parameter's hint (§2.10).
- `type alias "Paths" is a type, not a value`. Hint: `write a value of the type it names`.
- `Pal is missing field "x"` and `Pal has no field "y"`, for a struct literal written through an alias, `Mood has no member "Maybe"`, for an enum member, each with the note `Pal is Pt (daemon.afk:6)` or `Mood is Verdict (daemon.afk:4)` and the hint the type's own message has.
- `type alias "Step" is not callable`, with the note `only procs, agents, sessions, prelude functions, std functions and plugin actions are called`. Hint: `declare a parameter of type Step and call that`.
- `cannot assign to type alias "Paths"`. Hint: `a type alias is a type`.
- `expected Step, found proc(cmd: str) -> bool`, with the note `Step is proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool (daemon.afk:4)` after the note at the place, one for each alias the expected type names.
- `Slot takes 1 type: write Slot[…]`, for a bare `Slot` or another count of types where a type is written, and `Box takes 1 type: write Box[…]` for `Whole :: Box`. Hint: `write Whole[T] :: Box[T]`.
- `Ints takes no types: it is Box[int]`, at the brackets of `Ints[str]`. Hint: `drop the brackets: Ints`.
- `Pair[Half57, Half57] is a type made of more than 256 types`, at the type of `Half56 :: Pair[Half57, Half57]` where a chain of aliases first passes an instance's bounds, `Twice57[Pair[T, T]] is a type made of more than 256 types` at a type written with an alias that would make one past it. Hint: `write a smaller type, or alias types that do not grow at each step`.
- `Int_Pair takes 1 type in its brackets, found 2`, for a literal through an alias. Hint: `write one type for each of B, in order`.
- `type parameter "item" is not cased as a type`. Hint: `a type's name starts with a capital and holds a small letter: rename it to "Item"`.
- `a type alias with type parameters is declared at the top level`, for one in a block. Hint: `move Inner to the top level of the file`.

## 3. Expressions

### 3.1 Precedence

From tightest to loosest:

| Level | Operators | Operands |
| --- | --- | --- |
| 1 | literals, names, `( … )`, a call `f(…)`, `ask f(…)`, a field `a.b`, an index `a[i]`, a struct literal `Name{ … }`, an `if … else`, a `match`, a `with` | `ask` takes a call to an agent or a session (§7.3) |
| 2 | unary `-`, unary `!` | `-` on an `int`, `float` or `duration`; `!` on a `bool` |
| 3 | `*` `/` | two `int`s, or two `float`s |
| 4 | `+` `-` | §3.2 |
| 5 | `\|>` | any value on the left, a name or a call on the right (§3.8) |
| 6 | `??` | a `T?`, never a result, on the left (§3.5) |
| 7 | `==` `!=` `<` `<=` `>` `>=` | §3.3; never chained |
| 8 | `&&` | `bool`s, short-circuit |
| 9 | `\|\|` | `bool`s, short-circuit |

```text
expr       = or_expr
or_expr    = and_expr { '||' and_expr }
and_expr   = comparison { '&&' comparison }
comparison = coalesce [ ( '==' | '!=' | '<' | '<=' | '>' | '>=' ) coalesce ]
coalesce   = pipe { '??' pipe }
pipe       = sum { '|>' sum }   (§3.8)
sum        = product { ( '+' | '-' ) product }
product    = unary { ( '*' | '/' ) unary }
unary      = ( '-' | '!' ) unary | postfix
postfix    = primary { '.' identifier | '[' expr ']' | '(' [ args ] ')' | '{' [ inits ] '}' }   (§3.6, §3.7, §2.5)
primary    = literal | identifier | enum_lit | '(' expr ')' | if_stmt | match_stmt | with_stmt
           | 'ask' postfix   (through its first call, §7.3)
           | jailed_stmt   (§8.2)
           | inline_proc   (§6.4)
```

- Operators on one level associate left to right: `a - b - c` is `(a - b) - c`, and `a ?? b ?? c` is `(a ?? b) ?? c`.
- `!` binds tighter than comparison: `!a == b` is `(!a) == b`. Write `!(a == b)`, or `a != b`. `!` applies to a whole call, so `!list.contains(xs, x)` needs no parentheses.
- Comparisons do not chain: `a < b < c` is an error.
- `+` binds tighter than `??`, and `??` tighter than comparison: `n ?? 0 + 1` is `n ?? (0 + 1)`, and `n ?? 0 > 3` is `(n ?? 0) > 3`.
- `|>` sits between `+ -` and `??`: `a |> f |> g` is `g(f(a))`, `n + 1 |> int.to_str` pipes the sum, `s |> int.from_str |> ok ?? 0` falls back on the parse, and `xs |> len == 0` compares the length. `!` binds tighter, so a negated pipe is written `!(xs |> list.contains(x))`.
- `&&` and `||` inside the text of a `$` line or an `sh("…")` string are the shell's.
- `ask` binds to the postfix run that follows it up to and including its first argument list, and no further: `ok(ask critic(p)) ?? ""` falls back on the reply, `match ask critic(p) { … }` matches it, and `ask c.critic(p).cost` reads the field off the result, where the `.cost` after the call belongs to the asked result. A parenthesised callee, `ask (pick())(p)`, is read to its first argument list too.
- An `if … else`, a `match` and a `with` where a value stands are values: the value of the block that runs (§4.5, §4.14, §4.12). `x := if ok { 1 } else { 0 }` is the local `x` the chosen branch gives.

**Errors**

- `comparisons do not chain`, once per chain. Hint: ``join them with `&&`: `a < b && b < c` ``.
- `` unexpected `|` ``. Hint: ``` `||` is logical or ```. And `` unexpected `&` ``, hint ``` `&&` is logical and ```.
- `` unexpected `?` ``, for a `?:` conditional. Hint: ``` `??` gives a fallback for nil; `T?` is an optional type ```.
- `` unexpected character `%` ``. Hint: `delete it`. There is no `%`, no `++` and no bit operator.
- `` unexpected `..<` ``, outside a `for` head. Hint: ``` `..<` makes a range only in a `for` head: `for i in 0..<n` ```.
- `` unexpected `<-` ``, for an arrow from a prompt to an agent or a session. Hint: `an agent is asked with its prompt: ask critic("Review it")`, the agent and the prompt copied from the source, either one shown as `…` when it runs over several lines (§3.7).
- `` expected an expression, found `<token>` ``.

### 3.2 Arithmetic and joining

- `int` takes `+ - * /` and unary `-`. `/` truncates toward zero.
- `float` takes `+ - * /` and unary `-`. `/` is true division.
- `duration` takes `+` and `-` with another duration, and unary `-`. There is no `*` or `/` on durations.
- `int` and `float` never mix: `1 + 0.5` is an error, written `float(1) + 0.5`. Nor does either mix with a duration.
- `+` takes no strings: `BASE + "/api"` and `"n=" + 3` are errors. A string is built with interpolation, `"#{BASE}/api"` and `"n=#{int.to_str(n)}"`, which takes only a `str` (§1.8), so a value of another type is written through its call. `-`, `*` and `/` take no strings either.
- `+` takes no lists: two lists are joined by `list.concat(a, b)` (§14.24).

<!-- validate: steps -->
```afk
done := 7
total := 9
percent := done * 100 / total
ratio := float(done) / float(total)
eta := 4m30s - 30s + 1h
label := "build #{int.to_str(done)} of #{int.to_str(total)} — ビルド"
checks := ["cargo fmt --check"] |> list.concat(["cargo test --workspace"])
$ echo #{int.to_str(percent)} #{float.to_str(ratio)} #{duration.to_str(eta)} #{label} #{int.to_str(len(checks))}
```

`percent` is `77`, and `duration.to_str(eta)` is `1h4m`.

**Errors**

- `cannot apply + to int and float`, and the same for `-`, `*`, `/` and the other order. The hint converts the int side: ``write `float(1) + 0.5` ``, or ``convert the int side with `float(…)` ``.
- `cannot apply + to int and duration`, and other operands `+` does not take. Hint: `+ takes two ints, two floats or two durations`.
- `cannot apply - to str and str`. Hint: `- takes two ints, two floats or two durations`.
- `cannot apply * to duration and int`. Hint: `* takes two ints or two floats`.
- `cannot apply - to str`, for a unary `-`. Hint: `- negates an int, float or duration`.
- `+ takes no strings`, at the outermost `+` of a chain with a `str` on either side of any of its `+`s, once for the chain, whatever the other operand is. The hint writes the whole chain as one interpolated string, a literal's text as written, a `str` operand as `#{…}` and any other operand as `#{…}` of the call that gives its text: `write "n=3"` for `"n=" + 3`, `write "#{BASE}/api"` for `BASE + "/api"`, `write "n=#{int.to_str(count)}"` for `"n=" + count`, `write "#{first} #{last}"` for `first + " " + last`. Where an operand is a `str?`, the hint is its nil check; where it is a value no call writes as text, such as a list, or spans several lines, it is `build strings with interpolation: "#{a}#{b}"`.
- `+ takes no lists`, at the `+` of two lists of any item types. Hint: `write list.concat(a, b)`, the operands as written, as in `write list.concat(xs, [ "日本" ])`. A list beside a `str` is `+ takes no strings`.
- Fails the run on an int or float division by zero, `0.0 / 0.0` included (`division by zero`), and on a result past the 64-bit range (`integer overflow`, `float overflow`, `duration overflow`). In a constant, each of these is a load error with the same message.

### 3.3 Comparison

- `==` and `!=` compare two values of one type: ints, floats, bools, strings, durations, values of one enum, lists and maps (item by item), structs (field by field), handles (the same item: one plugin, handle type and `key`), readings of the clock (the same reading) and references to definitions (the same definition). `-0.0 == 0.0`, and `90m == 1h30m`.
- `<`, `<=`, `>` and `>=` order ints, floats, durations, strings and `time.Time` values. Strings order byte-wise, and times by when they are: by their monotonic readings when both hold one (§14.8).
- Two values of different types never compare, an int and a float included: convert one.
- A `T?` compares with `nil`, with a `T` and with another `T?`. `nil` equals only `nil`.
- Some values never compare: proc values, an `afkd.Process_Result`, an `afkd.Run`, errors (only with `nil`), and a struct with such a field.
- There is no membership operator. `list.contains(xs, x)` (§14.24) tests whether an item of a list equals `x`, and `map.has_key(m, key)` (§14.25) whether a map holds a key. `x` is typed as the list's item, so a `Member` takes the list's enum. Both are calls, and both run at load, as `len` does (§5.2): a constant, top-level or local (§5.4), a setting (§5.3) and a parameter's default (§6.2) may call either. A field's default (§2.5) and the arguments of an agent declared with `::` (§7.1) call no function but `env.get(…)`, so they call neither.

<!-- validate: steps -->
```afk
branches := ["master", "release/2.0", "feat/日本語"]
owners := { blog: "ada", "web-ui": "グレース" }
branch := env.get("BRANCH") ?? "master"
if branches |> list.contains(branch) && !(owners |> map.has_key("docs")) {
  $ echo #{branch} is tracked
}
if "release/1.9" < "release/2.0" && 90m == 1h30m && -0.0 == 0.0 {
  $ echo ordered
}
```

**Errors**

- `cannot compare int with str`. Hint: `compare values of one type`. For an int and a float the hint converts one side: ``write `float(n) < 0.5` ``.
- `cannot order list[str]`. Hint: `<, <=, > and >= take ints, floats, durations, strings and time.Time values`.
- `afkd.Process_Result values cannot be compared`, and the same for other values that do not compare. Hint: `compare their fields one by one`.
- `in is not an operator; test membership with a call`, for `x in xs`. The hint writes the call under the names the file binds the packages to: `write map.has_key(counts, t)`, `write list.contains(TARGETS, Staging)`, or, for `!(x in xs)`, `write !list.contains(xs, x)`. When the right side's type is not known it names both: `write map.has_key(m, x) over a map, or list.contains(m, x) over a list`. Where the file lacks the import, the hint ends `, and add import "std:list" at the top of the file`, or `"std:map"`, or both: `, and add import "std:map" and import "std:list" at the top of the file`.
- `cannot compare int with str`, for a `list.contains` item of another type. Hint: `the second argument of list.contains is one item of the list`.
- `expected a list, found str`, for `list.contains` given a string, with §14.24's hint toward `str.contains`; `expected a map, found list[str]`, for `map.has_key`.
- `a constant must be known at load: a call is not`, for a call of any std function but `env.get(…)`, `len` among them, in a field's default (§2.5) or the arguments of an agent declared with `::` (§7.1). Hint: `a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals`.
- The `nil` comparisons' errors are §2.6's.

### 3.4 Conditions and logical operators

- A condition, the operands of `&&` and `||`, and the operand of `!` are `bool`s. Nothing else is true or false: there is no truthiness for strings, numbers, lists, maps, results or errors.
- `&&` and `||` short-circuit: the right side is evaluated only when the left does not decide the result.

<!-- validate: steps -->
```afk
name := env.get("RELEASE_NAME") ?? ""
notes := ["fix the café menu", "日本語の翻訳"]
if name != "" && len(notes) > 0 || fs.exists("RELEASE.md") {
  $ echo releasing #{name}
}
```

**Errors**

- `a condition is a bool, found <type>`. The hint says how to make one: `compare it: name != ""`, `compare it: len(xs) > 0`, `test its length: len(xs) > 0` for a list, `test whether it failed: outcome.error != nil` for an outcome, `match it: match made { Ok() => …; Err(e) => … }` for a `result[nil, E]` and `read it with match, or drop the error where it shows: ok(r) ?? …` for any other `result[T, E]` (§2.13), `compare it with nil: moved != nil` for an error, and `flag may be nil: give a fallback, flag ?? false` for a `bool?`.

### 3.5 Fallback

`left ?? right` is `left`, or `right` when `left` is `nil`. It takes a `T?` alone: `nil` says only that a value is missing, but an `Err` says what went wrong, so a result is read with `match` (§4.14), or its error is dropped where it shows with `ok(r) ?? …`.

- The left side is a `T?`: a `T?` local, parameter, field or call, a map read, or `env.get(name)`. A side that is never `nil`, such as `false` or a `str` constant `REPO`, is an error: `??` is not a falsy check, and an empty string is kept.
- A result on the left is an error, `?? takes a T?, found result[list[str], fs.Error]`, whose hint is the two ways out. What follows it is typed as the result's `Ok` type, so the one mistake is reported once.
- `ok(r: result[T, E]) -> T?` gives the `Ok` value of `r`, or `nil` on `Err` (§14.2), so dropping an error is written out at the call: `ok(fs.read_file(p)) ?? ""` is the text, or `""` when the file cannot be read (§4.13). `r |> ok ?? …` reads the same. `ok` of a value that is no result is an error, `expected a result, found <type>`.
- The right side is a `T`, and so is the result. A right side that is a `T?` makes the result a `T?`, which is how `a ?? b ?? c` chains.
- `x ?? nil` is an error, since it says nothing. `ok` of a result whose `T` is a `T?` itself, such as `git.current_branch()`'s `result[str?, git.Error]`, is that `str?`: `ok(git.current_branch())` is `nil` on `Err` as on a detached head.
- The right side may be `fail(…)` (§4.9): `branch := state["branch"] ?? fail("no branch")` is a plain `str`, and the `fail` runs only when the left side is `nil`, which is what an `ok` of an `Err` is.
- A `result[T, E]?` is a `T?` like any other, so it stays legal on the left: `??` gives the right side on `nil` alone, and keeps an `Ok` or an `Err` whole. So `lane_of(name) ?? Err("no lane")`, with `lane_of` returning a `result[int, str]?`, is a `result[int, str]`, for a `match` to read, and a map read of a `map[str, result[int, str]]` is the same. A second `??` after it wraps it in `ok(…)`: `ok(lane_of(name) ?? Err("no lane")) ?? 0`.
- Like the other prelude words, `ok` is reserved and runs at load (§5.2, §1.6); no local or parameter takes its name (§12.6).

<!-- validate: steps -->
```afk
hook := env.get("HOOK_API") ?? "dev-hook"
ports := { web: 8788 }
port := ports["api"] ?? 8789
alias: str? = nil
label := alias ?? env.get("USER") ?? "unnamed — 名無し"
state := { branch: "feat/café" }
branch := state["branch"] ?? fail("no branch in the state")
retries := (env.get("RETRIES") ?? "") |> int.from_str |> ok ?? 3
match "四二" |> int.from_str {
  Ok(n) => $ echo #{int.to_str(n)}
  Err(e) => $ echo "not a number: #{e.message}"
}
$ echo #{hook} #{int.to_str(port)} #{label} #{branch} #{int.to_str(retries)}
```

**Errors**

- `the left side of ?? is never nil`. Hint: `?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)`.
- `?? takes a T?, found result[list[str], fs.Error]`, for a result on the left, at the left side. Hint: `read the error with match: match fs.glob("*") { Ok(v) => …; Err(e) => … }, or drop it where it shows: ok(fs.glob("*")) ?? …`, the left side as written.
- `expected str, found nil`, for `x ?? nil`. Hint: `only a str? holds nil; a str never does`.
- `expected str, found int`, for a fallback of another type. Hint: `write "1"`.

### 3.6 Field access and indexing

```text
field = postfix '.' identifier
index = postfix '[' expr ']'
```

- `a.b` reads a field of a struct, a handle or a built-in value (§2.5, §2.8, §2.10). On a package, a std package or a plugin it selects a member: `shared.REPO`, `fs.read_file`, `kanban.Card`. On a service, `.1` selects an instance copy (§10.6).
- `m[key]` reads a map's key, any key of its key type: `m["blog"]`, `m[name]`, `m["web-ui"]`, `m["#{repo}-dir"]`, and `counts[Staging]` for a map keyed by an enum. `m.b` on a map is an error, in code and in a setting alike: a dot never reads a key.
- A key read is a `T?` (§2.6), off a constant too. A path of literal keys off a constant, `SITES["blog"]`, is checked at load besides: a key the constant does not have is a load error, on the left of `??` too. A read past a key, `SITES["blog"]["dir"]`, indexes a `T?`, which is an error: read the key into a local or give it a fallback first. A list read is a `T?` as well, below.
- `xs[i]` indexes a list from `0`. A list read is a `T?` for a list of `T`, as a map read is (§2.6): the item, or `nil` for a negative index and for one at or past `len(xs)`. It is read as any `T?` is, with `??`, a check against `nil` or a local that narrows once, and it fails nothing: `xs[5] ?? "none"` is `"none"` for a list of two. A read past an index, `xs[0][1]` or `xs[0].name`, indexes or reads a `T?`, which is an error: read the item into a local or give it a fallback first.
- A path of literal keys and literal indexes off a constant list, `PORTS[0]`, is checked at load besides: a literal index, an int or `-` before one, that the constant does not have is a load error, on the left of `??` too, in code, in a setting and in a constant. A list literal's read, `[ 1, 2, 3 ][5]`, a computed index, an index held in a name, and a read off a copy of the constant in a local are read at run time, `nil` when missing, as a map's key is.
- A write is not a read: `xs[i] = v` and a `mut xs[i]` argument fail the run when `i` is negative or at or past `len(xs)`, with `index 5 is out of range for a list of 2 items` (§4.4, §4.13).

<!-- validate: decl -->
```afk
SITES :: {
  blog: { dir: "/srv/blog", owner: "ada" },
  "web-ui": { dir: "/srv/web ui", owner: "グレース" },
}

BLOG     :: SITES["blog"] ?? { dir: "/srv", owner: "nobody" }
BLOG_DIR :: BLOG["dir"] ?? "/srv"

owner_of :: proc(site: str) -> str {
  entry := SITES[site]
  if entry == nil {
    fail("no site #{site}")
  }
  entry["owner"] ?? "nobody"
}

first_check :: proc(checks: list[str]) -> str {
  checks[0] ?? ""
}
```

**Errors**

- `a map key is read with brackets`, once per path. Its hint writes the whole path in brackets, each key as the map's key type takes it: `write SITES["blog"]["dir"]`, `write m[.b]` for a map keyed by an enum, or for a write, `write m["b"] = "v"`.
- `constant map SITES has no key "<key>"`, for a literal key the constant does not have, on the left of `??` too. Hint: `did you mean "blog"?`, or `its keys are blog`.
- `index 5 is out of range for a list of 3 items`, for a literal index a constant list does not have, in code, in a setting and in a constant, on the left of `??` too. Hint: `its indexes are 0 to 2`, or `the list is empty`. A read at run time never fails: it is `nil`. A write to an index that is not there fails the run with the same message.
- `.1 selects a service's instance copy`, with the note `this is a map[str, str]`. Hint: `drop .1`.
- `package shared is not a value`, and `std namespace fs is not a value` and `plugin kanban is not a value`. Hint: `name one of its members, as in shared.<name>`. A std namespace read bare, where a function of its name is declared by another package, `map(xs, f)` with `std:map` imported and `std:list` declaring `map`, has the unknown-name hint of §12.6 as a second hint: `map is in std:list: list.map`. Where the file does not import the namespace, that is the whole error: `unknown name "map"` with that hint, and no missing-import error for the namespace.
- `package shared has no name "<name>"`, and `std namespace fs has no member "<name>"`. The hint names the nearest, `did you mean "develop" (shared/queues.afk:1)?` for a package's name, with where it is declared, and `did you mean "read_file"?` for a std namespace's member, or lists the members.
- `std namespace env is not a value`, for `env[…]`, and `std namespace env has no member "HOME"`, for `env.HOME`. Hint: `write env.get("HOME")`.
- The `nil` errors of reading through a `T?` are §2.6's.

### 3.7 Calls

```text
call = postfix '(' [ args ] ')'
args = arg { ',' arg } [ ',' ]
arg  = [ identifier '=' ] [ 'mut' ] ( expr | type )
```

- Procs, values of a proc type, agents, sessions, the prelude's functions, the std packages' functions and plugins' actions are callable. An agent or a session is called with its prompt, with `ask` in front of the call, `ask critic(prompt)` (§7.3); the same call without it is a load error.
- Arguments bind positionally, in order. A parameter declared with `~` is named-only, and a call passes it as `name=value`, without the `~`: `sh("make", timeout=5m)`. The `~` is the signature's; the `=` already says the argument is named. A named argument follows every positional one.
- **No short form.** A local passed to the parameter of its own name is written whole, `timeout=timeout`, and `afk fmt` keeps it so.
- **A `mut` argument.** A parameter declared `mut` is the caller's variable (§6.2), so the call writes `mut` before its argument: `push(mut problems, "x")`, or after a name, `xs=mut problems`. The argument is a name declared `mut`, or a field or an item reached through one, `mut card.labels` or `mut runs[i]`: the places an assignment may change (§4.4). The call resolves the place once, passes a copy of its value in as the parameter, and when the proc returns writes the parameter's final value back to the place, so the caller sees the change at once (§2.12). A proc that fails writes nothing back, and the failure ends the run (§4.13). A `mut` parameter is positional, so `xs=mut problems` binds as any positional parameter passed by name does, and reports it.
- **Its type.** The place's declared type is exactly the parameter's type, not any type that fits it: a `str` variable is no `str?` one for a callee that may set it to `nil`, and a `str?` variable narrowed to `str` by a check is no `str` one (§2.6). A call that passes a variable `mut` ends every narrowing of it, as an assignment does.
- **Once.** One call passes a variable `mut` once. Two places where one holds the other, `mut a` with `mut a.items`, are an error, and so are two items of one list, `mut xs[0]` with `mut xs[1]`, since an index is not known until the call runs. Two fields, `mut p.first` with `mut p.last`, and two variables are apart. In a `parallel` branch (§4.11) a `mut` argument that names a local declared outside the branch is an error, as assigning it is.
- **Only procs.** A proc and a value of a proc type take `mut` arguments, an `fn.partial` one included (§6.6). `list.push`'s `xs` and `map.delete`'s `m` are the two `mut` parameters of the prelude's and the std packages' functions (§14.24, §14.25). Plugins' actions and agents have none either, so `mut` before one of their arguments, or of any other std function's, is an error, and a piped value is never `mut`: `xs |> push("x")` is `push(xs, "x")`, which fails for a `mut` parameter.
- **A type argument.** One call takes a type, in brackets before its arguments, as a call's reply type is written (§7.4): `json.decode[T](text)`, whose `T` is written as §2.1 writes a type, `Row`, `list[Row]`, `map[str, int]`, `list[Row?]` or `shared.Repo` (§14.10). A type is not a value, so no call takes one among its arguments: tokens there that read as a type and not as an expression, such as `list[Row?]` and `Row?`, are `a type is not a value`. Inside `json.decode`'s brackets every word is read as a parameter's type is, whatever local, parameter, constant or proc of that name is in scope, so `json.decode[list[str]](raw)` decodes a `list[str]` beside a local named `list`, and `json.decode[n](text)` is `unknown type "n"`. `afk fmt` prints the brackets as the type they hold.
- An argument list over several lines follows the comma rules of lists (§1.7).
- A value of a proc type is called as the proc it holds is, `step(dir)` or `c.run(dir)`: its positional arguments in order, its `~` ones by name, and a parameter its type marks `= _` left out at will, the proc filling it with its own default when the call runs (§2.7). A positional parameter's name is the type's own, `t` in `proc(c: str, t: int = _)`, and a call that fails through a value fails with a direct call's message, the callee named as written.
- A call is an expression. A call that returns nothing stands only as a statement.
- A call to a proc that returns several values stands only on the right of a destructuring, `a, b := f()` or `a, b = f()`, or of `_ = f()`. Its values are never spread: `g(f())` and `return f()` pass one value. A std call that can fail and gives a value returns one `result[T, E]` (§2.13, §4.13), never two values.
- A call never fails the run by itself: its failure is a value the caller reads (§4.13). A call whose one value is a result that is never used is a load error, and one whose value is any other is a warning (§4.2).

<!-- validate: decl -->
```afk
retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

split :: proc(line: str) -> str, str {
  return line, "日本 ✓"
}

push :: proc(mut xs: list[str], x: str) {
  list.push(mut xs, x)
}

nightly :: proc() {
  if !retry("cargo test --workspace", 5, pause=1m) {
    fail("the tests never passed")
  }
  head, _ := split("release notes — リリース")
  _ = exec(["git", "tag", "--annotate", "nightly", "--message", head], timeout=1m)
  mut problems := ["日本"]
  push(mut problems, head)
}
```

After `push(mut problems, head)`, `problems` holds two items.

**Errors**

- **The signature.** Each error below about how a call passes its arguments, `has no parameter`, `missing argument`, `is passed twice`, `is positional`, `is mut, so the call changes it`, `is not mut`, `is named-only`, `a positional argument cannot follow a named one` and `takes n positional argument`, ends with a note that writes the callee's signature as `afk doc` prints it, so the fix is read from the message alone: `note: list.push(mut xs: list[T], x: T)` for `list.push(names)`, `note: apps.deploy(target: str, ~version := "1") -> bool` for a proc of package `apps`, `note: deploy(target: str) -> bool` for one of `main`, and `note: with locker.lock(name: str, ~wait := 30s, …)` for a plugin's withable. The callee is written by the name `afk doc` gives it, even where the call goes through an `as` name. A std function, a proc of the config, a plugin action or withable and `fn.partial` carry it; a call through a value of a proc type, a call to a local definition (§4.4) or to a proc declared in a test file, `claude.agent(…)`, a call to an agent and a send carry none, since `afk doc` has no entry for them.
- `<callee> has no parameter "<name>"`, as in `sh has no parameter "timout"`. Hint: `did you mean "timeout"?`, or `its parameters are card, list and at`.
- `missing argument <name> of <callee>`, or `missing arguments target and version of deploy`, with a note at the declaration.
- `<name> is passed twice`, with a note at the first. Hint: `remove one of them`.
- `a named argument takes no ~`, for `~timeout=5m`, `~pause`, `~cfg.pause` or `~pick()`. Hint: `write timeout=5m`, `write pause=pause`, `write pause=cfg.pause`, or `write name=pick()`.
- `<name> is positional`, for a positional parameter passed by name, `cmd="cargo test"`. Hint: `pass it in its place`.
- `<name> of <callee> is mut, so the call changes it`, at an argument written without `mut` for a `mut` parameter. Hint: the call written with it, `write push(mut problems, …)`: the callee, `…, ` for the arguments before it and `, …` for those after.
- `<name> of <callee> is not mut`, at the `mut` before an argument whose parameter is not `mut`, and before any argument of a prelude or std function but `list.push`'s `xs`, a plugin action or an agent. Hint: `drop the mut`.
- `` `<argument>` is not mut ``, for an argument written `mut` that is no name declared `mut`, nor a field or item of one: a loop variable, a constant, a call or a literal, as in `` `len(xs)` is not mut ``. Hint: `copy it into a local with mut copy := <argument>, and pass that`. A local, a parameter or an arm's name that is not declared `mut` gets the error and the hint of §4.4.
- `mut <name> of <callee> is a <type>, and <argument> is a <type>`, for a place whose declared type is not the parameter's. Hint: `a mut argument has its parameter's type: pass a <type> variable`.
- `<name> is passed mut twice`, at the second of two places of one call where one holds the other, with a note at the first. Hint: `pass it once`.
- `` `mut` passes a variable only to a mut parameter ``, for a `mut` before an argument of a call that has no parameter to take it. Hint: `drop the mut`.
- `<name> is named-only`, for a positional argument past the positional parameters, naming the first `~` parameter that takes its type, or for a `Member` the first whose enum has it. Hint: `pass it by name: timeout=5m`.
- `a positional argument cannot follow a named one`. Hint: `pass positional arguments first`.
- `<callee> takes 1 positional argument`, for one past them that no `~` parameter takes, or past a callee's with none. Hint: `its named-only parameters are via and retries, and none takes a bool`, `its named-only parameter is at, which does not take a str`, or `remove the extra argument`.
- `expected str, found int`, for an argument of the wrong type, with a note at the parameter.
- `<kind> "<name>" is not callable`, as in `constant "LIMIT" is not callable`, with the note `only procs, agents, sessions, prelude functions, std functions and plugin actions are called`. Hint: `remove the ( ) to read it: LIMIT`.
- `<callee> returns 2 values, where one value is expected`. Hint: `destructure them first, one name per value: a, b := split(…)`.
- `the brackets after json.decode hold the type it reads`, for brackets that spell no type, as in `json.decode[1](text)`, the callee written as the file calls it, `j.decode` under `import "std:json" as j`. Hint: `write a type, as in json.decode[list[Row]](text)`.
- `json.decode has no type to read the text as`, for a call without brackets that is not the operand of an `ok(…)` on the left of a `??` giving a typed local its value, as in `rows := ok(json.decode(text)) ?? [ ]`, at the callee. Hint: `write it in brackets, json.decode[list[Row]](text), or give the local it goes to a type: rows: list[Row] = ok(json.decode(text)) ?? [ ]`.
- `a type is not a value`, for a type where a value goes, as in `len(list[int]?)`. Hint: `only json.decode takes a type, in brackets: json.decode[list[Row]](text)`, and for a `T?` ``?? gives a fallback for nil; `T?` is an optional type, which only json.decode's brackets take``.
- `<callee> returns nothing, so it is a statement only`. Hint: `call it on a line of its own`.
- `plugin kanban has no action "<name>"`. Hint: `its actions are add_label, add_member, comment or move_to`, or the nearest.
- `prelude function "sh" is not a value`, and `fs.read_file is a function`, for a function read without a call. Hint: `call it: sh(…)`.
- `prelude function "queue" is not a value`, for an old `queue.set_capacity(…)`, where `queue` is the prelude's function and no namespace. Hint: the package that declares the function, as the unknown-name hint of §12.6 writes it: `set_capacity is in afkd: afkd.set_capacity`.
- `std namespace fs has no member "read"`, for `fs.read`. Hint: `write fs.read_file`.
- `` missing `,` between arguments ``. Hint: ``separate arguments with `,` ``. And `` trailing `,` in a one-line argument list `` and `` missing trailing `,` in a multi-line argument list ``, as for lists.

### 3.8 Pipes

```text
pipe = sum { '|>' sum }
```

- `x |> f` is the call `f(x)`, and `x |> f(a, b=c)` is the call `f(x, a, b=c)`: the left side goes in as the first positional argument, in front of any the call writes. The std packages take the value a call works on first, `str.trim(s)`, `int.from_str(s)`, `str.split(s, "-")`, `fs.stat(p)`, so a chain of calls reads in the order it runs.
- The right side is a name of anything callable, as a call's callee is (§3.7): a proc, a package's or a std package's function (`str.trim`), a prelude conversion (`int`), or a local or parameter of a proc type. An agent or a session is no right side: it is asked with `ask`, so `p |> critic` is the load error `critic is an agent, call it with ask`, whose hint writes `ask critic(p)`, and `p |> ask critic` is no syntax. Or it is a call of one, whose arguments follow the piped one. Empty parentheses add nothing, `x |> f()` is `x |> f`, and a call with a type in brackets keeps them: `text |> json.decode[Row]()`.
- Everything after that is the call written out: how its arguments bind, defaults, named-only parameters, types, the value it gives, and every error, which names the callee as §3.7's do. An error about one argument is at that argument; one about the call as a whole spans the pipe from its left side.
- `afk fmt` writes one space on each side of `|>`. A chain too long for its line is broken before each `|>`, one step a line, each one indent in from the line the chain starts on; a line that starts with `|>` continues the line before (§1.3).
- `afk fmt` also writes a call on its own type's value as a step, so the value flows left to right: `str.trim(s)` is written `s |> str.trim`, and `ok(fs.read_file(p)) ?? ""` is written `fs.read_file(p) |> ok ?? ""`. It reads that off the callee's declared signature (§14), with no type check, one file at a time. A call into a std package named after a type, `str`, `int`, `float`, `bool`, `duration`, `list`, `map`, `result` or `time`, is a step when its first parameter is declared as the package's own type, or when it is a `str` and the call gives the package's type, a `result` of it or an optional of it: the parsers `int.from_str`, `float.from_str`, `bool.from_str`, `bool.parse_str` and `time.parse` are steps, so `int.from_str(str.trim(s))` is written `s |> str.trim |> int.from_str`. The prelude's `ok` is one too. These stay calls: `str.join`, whose first parameter is a `list[str]`, `str.from_enum`, `time.sleep`, `time.from_unix`, `time.now`, every call of a package not named after a type (`fs`, `re`, `math`), a call whose first argument is `mut` or named, a `|>` the author wrote, a call directly under `ask`, which reads only up to its first call, and a call inside a string's `#{…}`. So does a call whose first argument would not read back at the head of a chain: a map literal, a `$` value, an `if`, `match`, `with`, `jailed`, `parallel`, inline proc or `ask` value, or the name `match`. A first argument joined by `||`, `&&`, a comparison, `in` or `??` is put in parentheses, and so is a chain that is the operand of `!` or `-`, a side of `+ - * /`, the base of a field or an index, or a callee, as `|>` binds looser than those: `!(m |> str.ends_with("."))`, `(t |> time.since) + 5m`.

<!-- validate: decl -->
```afk
free_kib :: proc() -> int {
  out := (sh("df --output=avail -k .") |> ok ?? fail("df failed")).stdout
  lines := out |> str.lines
  match (lines[1] ?? "") |> str.trim |> int.from_str {
    Ok(kib) => kib
    Err(_) => fail("df printed no figure: #{out}")
  }
}
```

**Errors**

- `right side of |> is not a call`, at a right side that is no name and no call, such as a literal, `a + b`, `xs[0]` or `(f)`. Hint: ``write a name or a call after `|>`: `x |> f` or `x |> f(a)` ``.
- Every error of the call written out (§3.7): `expected str, found int` for a piped value of the wrong type, `missing argument sep of str.split` for `"a,b" |> str.split`.

## 4. Statements

Statements stand in proc bodies and in code slots, and run in order. The top level of a file holds imports, declarations and the `daemon` block, never a statement.

```text
statement = local | assignment | expr_stmt | if_stmt | match_stmt | for_stmt | 'break' | 'continue'
          | return_stmt | shell_line | parallel_stmt | with_stmt | jailed_stmt (§8.2) | block
          | local_declaration                              (§5.4)
```

### 4.1 Blocks

```text
block = '{' { statement } '}'
```

- `{ … }` groups statements and opens a scope. A local declared in a block is visible from its declaration to the block's end, and nowhere else.
- A bare block is a statement of its own, and gives nothing, unless it is a branch of a `parallel` whose value is used, which gives its last expression (§4.11). Its main use is grouping several statements into one `parallel` branch (§4.11).
- A block may also hold `::` declarations, which are visible in the whole block (§5.4).
- A block whose value is used gives the value of its last statement when that statement is an expression, and no value otherwise. Such a block is the body of a proc that declares one return type, `-> T`, which returns that value (§4.8), and a branch of an `if … else` (§4.5), an arm of a `match` written `=> { … }` (§4.14), the block of a `with` (§4.12), the block of a `jailed` (§8.2) or a bare block that is a branch of a `parallel` (§4.11) whose value is used: where a value stands, or as the last statement of a block whose value is used. The statements above the last run first, in the block's scope.
- An `if … else`, a `match`, a `with` or a `jailed` as that last statement gives the value its blocks give. When none of its blocks gives a value, each ending on a statement or on `return`, `break`, `continue` or `fail(…)`, it is a statement, and the block gives nothing.
- A bare `{ … }` where a value stands is a map literal (§2.3), never a block.
- `afk fmt` writes a block with nothing in it as `{}`, and lays out a block with statements as usual.

<!-- validate: steps -->
```afk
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
expr_stmt = call
```

- An expression standing alone as a statement is a call. Anything else, such as `x + 1` or a string, is an error, except as the last statement of a block whose value is used, which it gives (§4.1).
- A call standing alone never uses its value, unless the call returns nothing. When that one value is a `result[T, E]`, which `sh`, `exec`, an agent call, the `fs` and `git` calls, a plugin's action, and a proc of a config's own that returns one all give, it is an error: a config does not load with a result nobody reads (§2.13). Any other value is the `unused-value` warning, which `afk lint` reports and `afk validate` passes: an `E?`, a multi-value call, and any single value. The hint suits the value's type: a `result[T, E]` writes the `match` (§2.13), an error says to check it against `nil`, a multi-value call writes the destructuring, and any other value says to use it. Every hint offers `_ = …`, which drops the value on purpose.
- A call that returns nothing, such as `map.delete` or a proc with no `-> T`, never warns. A withable alone is §4.12's error instead.
- A `$` line standing alone is no call that gives a result: it yields nothing, and its failure fails the run (§4.10, §4.13), so nothing is left unread. A `$` command gives a result only as a value, after `:=`, `=` or `return`, and `_ = $ …` drops that one on purpose, as `_ = sh(…)` does.

<!-- validate: steps -->
```afk
mut cache := { stale: "v1", fresh: "v2 — 新" }
map.delete(mut cache, "stale")
_ = $ make lint
if Err(e) := sh("cargo test --workspace", timeout=30m, capture=false) {
  fail("command failed: cargo test --workspace (#{e.message})")
}
_ = ask reviewer("Review the diff in #{run.scratch_dir}")
```

Without its `_ =`, the last line is an error, and `afk validate` refuses the config:

```text
daemon.afk:11:5: error: the result[str, claude.Error] that ask reviewer(…) returns is never used
    ask reviewer("Review the diff in #{run.scratch_dir}")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: match it, as in match ask reviewer(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = ask reviewer(…)
✗ /home/you/.config/afkd/daemon.afk: invalid — 1 error
```

A value that is no result, such as `len(files)` alone, is the warning, and `afk lint` reports it as `unused-value`:

```text
daemon.afk:11:5: warning: unused-value: the int that len returns is never used
    len(files)
    ^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = len(…)
✗ /home/you/.config/afkd/daemon.afk: 1 finding — 33 rules over 1 file
```

**Errors**

- `an expression statement must be a call`. Hint: `assign it to a local with :=, or remove it`.
- `the <type> that <callee> returns is never used`, for a call whose one value is a `result[T, E]`, the callee of an agent call written with its `ask`, `ask critic(…)`. Hint: `match it, as in match sh(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = sh(…)`, and `Ok() => { }` for a `result[nil, E]`.
- `the result[bool, git.Error] that git.is_merged returns is never used`, and `the result[str, claude.Error] that ask critic(…) returns is never used`. Hint: `match it, as in match git.is_merged(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = git.is_merged(…)`, and `match it, as in match ask critic(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = ask critic(…)` for the agent's.
- Warning: `the <type> that <callee> returns is never used`, for any other value. Hint: `check it, as in err := last_error(…) then if err != nil { fail(err.message) }, or drop it with _ = last_error(…)` for a proc of a config's own that returns an `E?`, and `use it, as in a condition or an assignment, or drop it with _ = len(…)` for anything else.
- Warning: `the 2 values that split returns are never used`. Hint: `use them: a, b := split(…), or drop them with _ = split(…)`.

### 4.3 Locals

```text
local  = [ 'mut' ] identifier ':=' value
       | [ 'mut' ] identifier ':' type '=' value
       | bound { ',' bound } ':=' expr
bound  = [ 'mut' ] identifier | '_'
value  = expr | shell_value                                (§4.10)
```

- A name is immutable unless it is declared `mut`, which stands before the name it marks: `mut n := 0`, `mut hint: str? = nil`, `a, mut b := f()`. A name that is not `mut` holds what it was given to the end of its block, and whatever changes it, an assignment or a change to one of its fields or items (§4.4), needs the `mut`. `mut` covers the whole value: through a `mut` name its fields and items change too, at any depth. The same holds for a name a `match` arm binds (§4.14) and for a parameter (§6.2).
- `name := value` declares a local, typed by its value (§2.11). A local may hold an agent its value's call makes, `writer := claude.agent(model=model)` (§7.1). `name: T = value` declares one of type `T`, which the value must fit; `T` may be a `T?`, so `hint: str? = nil` is a local where `hint := nil` is an error. A `json.decode` without brackets inside an `ok(…)` on the left of a `??` in the value reads `T`, so `rows: list[Row] = ok(json.decode(raw)) ?? [ ]` decodes a `list[Row]` (§14.10). Either may take a `$` command as its value (§4.10).
- `name: T` with no value is an error: a local needs a value. Only a plain name takes a type, so there is no typed destructuring.
- Inside braces, `name :` on a line that reaches an `=` outside brackets is a typed local, so the braces are a block: `if done { said: str = ok(ask critic(task)) ?? "" }`.
- A local's name is new where it is declared: not declared earlier in the same block or an enclosing one, not a parameter, a loop variable or a local definition in scope, and not a top-level name of the package, a name the file imports or a prelude function's name (§12.6). No name hides another. The error is `` `str` is already the package std:str `` or `` `target` is already a parameter ``, with a note at the earlier name's declaration and the hint `give it another name`; a name declared twice in one block is `"x" is already declared in this block`.
- `a, b := f()` takes a multi-value call apart, one new local per value, in order. There are exactly as many names as values. `_` drops its value and declares nothing, and a destructuring of only `_` is an error: write `_ = f()`. A call that returns a `result[T, E]` gives one value, which a `match` takes apart (§4.14), never a destructuring. A `parallel { … }` of two or more branches takes apart the same way, one name per branch, each of its branch's own type (§4.11).

<!-- validate: steps -->
```afk
verdict := "pending — 保留"
attempts: int = 0
reply: result[str, claude.Error] = ask critic("Is the plan sound? Answer yes or no.")
plan := fs.read_file("#{run.scratch_dir}/plan.md") |> ok ?? fail("no plan to review")
readme := fs.read_file("README.md") |> ok ?? ""
$ echo #{verdict} #{int.to_str(attempts)} #{ok(reply) ?? "no answer"} #{int.to_str(len(plan))} #{int.to_str(len(readme))}
```

**Errors**

- `"<name>" is already declared in this block`, with a note at the first. Hint: ``use `=` to reassign`` when the first is `mut`, and otherwise ``declare the first mut, mut <name> := …, and assign it with `=` ``.
- `` `mut` marks only a local, an arm's binding or a parameter ``, for a `mut` before a `::` declaration, a loop variable, a struct field or `_`, or before an assignment or an expression. Hint: ``drop the mut: what :: declares never changes`` before a `::` declaration, ``drop the mut: a loop variable never changes; copy it into a local with mut copy := <name>`` for a loop variable, ``drop the mut: a field changes through the mut name that holds its struct`` for a field, ``drop the mut: _ binds nothing`` before `_`, and ``write mut before a name := declares: mut <name> := …`` before an assignment or an expression.
- Warning: `` `<name>` is mut but never changed ``, for a name declared `mut` that nothing changes (§18.3's `unused-mut`). Hint: `drop the mut`.
- `` local `<name>` is never read ``, for a local, a typed local, each name of a destructuring and a name a `match` arm binds that nothing reads, and `` loop variable `<name>` is never read `` for a `for`'s. It is a load error, not a warning, where a parameter's (§6.2) is the `unused-parameter` warning (§16.4). An assignment is no read. Hint: `rename it _<name> if it is unread on purpose`. A name that starts with `_` is never reported.
- `` `<name>` is already <what> ``, for a name that is in scope where a local is declared. `<what>` is one of `a local`, `a parameter`, `a loop variable`, `a local definition`, `a type parameter of <proc>`, `a top-level name of package <pkg>`, `the package <path>` (`the package std:str` for a std import, under any `as` name), `the plugin <install>`, `the prelude function <name>` or `the built-in jail unconfined`. The note is `declared here (<file>:<line>)` for a declaration and `imported here (<file>:<line>)` for an import, and a prelude function has none. Hint: `give it another name`. It is one error for every kind of name a program declares (§12.6).
- `<n> names, but <call> gives <m> values`. Hint: `give one name per value; _ drops one`.
- `<call> gives one <type>, not <n> values`, for a destructuring of a call that returns a result, as in `fs.read_file(p) gives one result[str, fs.Error], not 2 values`, at the call; `a, b = …` too. Hint: `match it: match fs.read_file(p) { Ok(text) => …; Err(err) => … }`, with the destructuring's own names, `_` kept as `_`. An assignment's targets are declared already, so for `text, err = …` the arms bind `v` and `e` and assign them: `Ok(v) => text = v; Err(e) => err = e`.
- `` `:=` declares a plain name ``, for `m.k := v` or `m.k, b := …`. Hint: ``assign into a field or index with `=` ``.
- `a destructuring of only _ keeps nothing` (§1.4).
- `` expected `=` and the local's value, found a line break `` (§2.11).
- `nil has no type of its own` (§2.6), and `fail never returns, so it has no value to bind` (§4.9).

### 4.4 Assignment

```text
assignment = place '=' value
           | place { ',' place } '=' expr
place      = identifier | '_' | place '.' identifier | place '[' expr ']'
```

- `name = value` assigns an existing local or parameter declared `mut` (§4.3, §6.2). The value has the place's type.
- `m["k"] = v`, `m[key] = v`, `xs[i] = v` and `s.field = v` assign into a `mut` local's or parameter's collection or struct (§2.12).
- Every change needs the `mut` of the name it is rooted at: `=`, a destructuring `=`, a field or item target at any depth, and a place a call passes with `mut` (§3.7), `list.push(mut card.labels, "x")` and `map.delete(mut m, k)`.
- `=` is the one way to give a place a value. A number is changed by writing it out, `n = n + 1`, `pause = pause - 10s`, and a string by interpolating it into itself, `label = "#{label} ✓"` (§3.2). A list grows by `list.push(mut xs, item)` and joins another by `list.concat(a, b)` (§14.24), and a map loses a key by `map.delete(mut m, key)` (§14.25). There is no `+=`, no `-=`, and no other `<op>=`: each is an error at the operator.
- `map.delete(mut m, key)` removes a key from the `mut` map it is passed and does nothing when the map lacks the key (§14.25).
- `list.push(mut m[k], x)` fails the run when `m` has no key `k`, as any place a `mut` argument names that is not there does: write `m[k] = (m[k] ?? 0) + v` to change a number there. A list index past the end fails the run too, for `mut xs[i]` as for `xs[i] = v`, though a read of it, `xs[i]`, is `nil` (§3.6).
- `x = nil` empties a `T?`, and ends any narrowing of `x` (§2.6).
- `a, b = f()` assigns a multi-value call's values in order. Each target is a place, or `_`, which drops its value. The count rules of §4.3 hold.
- `_ = expr` evaluates `expr` and drops its value, every value of a multi-value call included. It silences §4.2's warning.
- Constants, definitions, loop variables and the names of other packages are never assigned.

<!-- validate: steps -->
```afk
mut attempts := 0
attempts = attempts + 1
mut label := "build"
label = "#{label} ✓"
mut pause := 30s
pause = pause - 10s
mut sites := ["blog"]
list.push(mut sites, "web-ui")
sites[0] = "docs"
mut ports := { web: 8788 }
ports["api"] = 8789
ports["web"] = (ports["web"] ?? 0) + 1
map.delete(mut ports, "api")
mut merged := false
merged = git.is_merged("HEAD", into="origin/master") |> ok ?? false
mut hint: str? = "retry later — 後で"
hint = nil
$ echo #{int.to_str(attempts)} #{label} #{duration.to_str(pause)} #{int.to_str(len(sites))} #{bool.to_str(merged)} #{hint ?? "none"}
```

**Errors**

- `"<name>" is not declared`. Hint: ``declare it with `:=`: write `label := "日本"` ``, the statement written as a declaration.
- `` `<name>` is not mut ``, for a change to a local, a parameter or a name a `match` arm binds that is not declared `mut`, at the target, and for a `mut` argument (§3.7) rooted at one. Hint: `declare it mut <name> := …` for a local; for a parameter, `copy it into a local with mut copy := <name>, and change that`, or for a `mut` argument the parameter as written with `mut` in front, as in `declare it mut tries: int`, since passing it on changes the caller's variable; and `write mut before it where the arm binds it: mut <name>` for an arm's name. A change in code written as a slot without its `proc` and parentheses reports none, since that is reported as the mistake it is.
- `cannot assign to constant "<name>"`. Hint: `constants are immutable; copy it into a local with mut copy := <name>, and change that`.
- `cannot assign to agent "builder"`, and the same for any definition. Hint: `definitions are fixed at load`.
- `cannot assign to loop variable "<name>"`. Hint: `copy it into a local with mut copy := <name>, and change that`.
- `cannot assign to a name of package "shared"`, and of a plugin, a std package or the prelude. Hint: `declare a local with mut name := … and assign to that`.
- `expected str, found int`, for a value of another type, with a note at the declaration. Hint: `write "3"` for a literal, or the call that gives the value's text, `write int.to_str(n)`.
- `there is no +=`, and the same for `-=`, `*=`, `/=`, `&&=`, `||=` and `??=`, at the operator, whatever the place holds. Hint: the assignment written out, `write n = n + 1`, `write left = left - 5s` or `write m[k] = m[k] + v`, the value in parentheses when it is itself a binary expression, `write n = n - (1 + 2)`. On a string, `label += " ✓"` gets the string written as one interpolation, `write label = "#{label} ✓"`, and `label += n` for an int `n` the same with its call, `write label = "#{label}#{int.to_str(n)}"`. On a list, `xs += [ item ]` with one item written in place gets `write list.push(mut xs, item)`, and any other `xs += ys` gets `write xs = list.concat(xs, ys)`.
- `` expected `:=` or `=` after the names, found `+=` ``. Hint: ``declare the names with `:=`, or assign them with `=` ``.
- `cannot assign to this expression` (§2.12), and `fields of <type> are read-only` (§2.8).
- Fails the run with `no key "<key>"` for `list.push` onto a missing key, and with `index <i> is out of range for a list of <n> items` for a write, `xs[i] = v`, or a `mut xs[i]` argument, to an index the list lacks. A read of one is `nil` (§3.6).

### 4.5 `if`

```text
if_stmt = 'if' ( expr | pattern ':=' expr ) block [ 'else' ( if_stmt | block ) ]
```

- The condition is a `bool` (§3.4). Braces are required, and parentheses around the condition are not.
- An `if` may test one pattern instead, `if <pattern> := <value> { … }`, where the pattern is one a `match` arm takes on that value (§4.14), `_` and `mut` names aside: `Ok(v)`, `Err(e)` and `Ok()` on a `result[T, E]` (§2.13), and a member, with or without its places, on an enum (§2.4). The block runs when the pattern takes the value, and when it does not, the `else` runs, if there is one. Its places may be literals, as in `if Failed("red", code) := step`. It takes no `if` guard of its own: write the test in the block, or as an `else if`.
- The value is read in the scope around the `if`, so it sees none of the pattern's names. The pattern's names are locals of the block alone, under the rules of a `match` arm's names (§4.14): immutable unless marked `mut`, `_` binds nothing, and a name already in scope, one a local, parameter or local definition around the `if` holds or one the package, an import or the prelude holds, is `` `x` is already a parameter `` (§4.3). They are not visible in the `else`, nor after the `if`.
- A bare word in a pattern `if` is always a member, never a name that binds the value whole. One that names no member of the value's type is the error a `match` arm above the last gives.
- `_` and `mut e` take every case, so an `if` testing either always runs, and is an error: write the block alone, or bind the value with `mut e := <value>`.
- `else` and `else if` follow as they do on any `if`, and an `else if` may test a pattern too, whatever the `if` before it tests. The value must be a `result[T, E]` or an enum value, as for a `match`, and a pattern head says nothing of nil (§2.6).
- A pattern `if` covers nothing, so no case is required: the cases it does not take go to its `else`, or to nothing. Where a value stands, with an `else`, it is a value as any `if … else` is, every branch of one type.
- `else` and `else if` follow the closing `}` on the same line.
- A check against `nil` narrows a `T?` local or parameter where the check holds (§2.6).
- When every branch of an `if … else` ends its path, with `return`, `break`, `continue` or a call typed `!` such as `fail(…)`, code after it never runs, which is a warning.
- An `if … else` where a value stands is a value: the value of the branch that runs, each branch's block giving its last expression (§4.1). Every branch gives one type. A typed local, a parameter or a return type gives each branch its type, so one branch's `nil` fits a `T?`. With no type from the context, branches that give one type `X` and `nil`, or `X` and `X?`, in any order and any number, give an `X?`: `card := if title != "" { Card{ title } } else { nil }` is a `Card?`. Branches of two other types are `expected <first>, found <later>`, and `nil` in every branch has no type.
- A branch that ends its path with `return`, `break`, `continue` or a call typed `!` such as `fail(…)` gives no value, so it fits beside a branch of any type. Its `return`, `break` or `continue` leaves the statement the `if` stands in, as it would on a line of its own.
- An `if` without `else` gives no value. Where a value stands it is an error, and so is one that ends a block whose value is used when its own block ends on a value.
- An `if`, `match` or `with` value is code, so a constant, a parameter's default and a setting, which are known at load, cannot be one (§5.2, §6.1).

<!-- validate: decl -->
```afk
sign :: proc(n: int) -> str {
  word := if n < 0 { "minus" } else if n == 0 { "zero" } else { "plus — 正" }
  "#{int.to_str(n)} is #{word}"
}

owner :: proc(name: str, claimed: bool) -> str {
  who: str? = if claimed { name } else { nil }
  width := if claimed {
    pad := 2
    len(name) + pad
  } else {
    return "free"
  }
  "#{who ?? "nobody"} (#{int.to_str(width)})"
}

Card :: struct { title: str }

titled :: proc(title: str) -> str {
  card := if title != "" { Card{ title } } else { nil }
  (card ?? Card{ title: "none — なし" }).title
}
```

<!-- validate: decl -->
```afk
Verdict :: enum { Approved, Rejected, Blocked }

settle :: proc(verdict: Verdict, hint: str?) {
  if verdict == Blocked {
    fail("card unimplementable as written — see the card's comment")
  } else if verdict == Rejected {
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

A pattern `if` on a result, and one on an enum:

<!-- validate: decl -->
```afk
Step :: enum { Passed, Failed(str, int) }

read_notes :: proc(path: str) -> result[str, str] {
  if path == "" {
    return Err("no path — 日本")
  }
  Ok("notes of #{path}")
}

notes :: proc(path: str) -> int {
  if Err(e) := read_notes(path) {
    io.println("no notes: #{e}")
  }
  n := if Ok(text) := read_notes(path) { len(text) } else { 0 }
  n
}

describe :: proc(step: Step) {
  if Failed(why, _) := step {
    io.println(why)
  } else if Passed := step {
    io.println("passed")
  } else {
    io.println("unknown")
  }
}
```

**Errors**

- `` expected `{`, found `<token>` ``, for a condition with no braced block after it.
- `_ takes every case, so this if always runs`, at the pattern `_`. Hint: `drop the if and keep its block`. For `mut e` it is `mut e takes every case, so this if always runs`, hint `drop the if and bind it: mut e := <value>`.
- The errors of a `match` arm's pattern (§4.14) for a pattern that cannot take the value: `Step has no member "Ok"` for `Ok(v)` on an enum, `Passed is not a pattern of a result[str, str]`, `Failed carries 2 values, found 1`, and `cannot match a str` or `cannot match a Level?, which may be nil` for a value that is not a result or an enum.
- `` `<name>` is already <what> ``, for a name the pattern binds that is already in scope, with §4.3's note and hint.
- `unknown name "e"`, for a name the pattern binds read in the `else` or after the `if`.
- `` `else` must follow `}` on the same line ``. Hint: ``write `} else {` ``, or ``write `} else if … {` ``.
- `` `else` without `if` ``. Hint: ``` `else` follows an `if` block's `}` on the same line ```.
- Warning: `code after if/else never runs`, with the note `each branch of this if/else returns, breaks, continues or fails`.
- `an if used as a value needs an else`, at `if`. Hint: `add an else that gives a value: if <condition> { … } else { … }`, the condition copied from the source.
- `expected <first>, found <later>`, at the value of a later branch of another type, as in `expected str, found int`, with the note `the first branch gives <first> (<path>:<line>)`. Where a type is expected of the whole `if`, each branch is checked against it, with that type's note, as `local count is declared here (<path>:<line>)`. A branch that ends on an `if`, `match` or `with` of another type has the hint `end it on <first>, as the first branch does`, as in `end it on an int, as the first branch does`.
- `the if is used as a value, but this branch's last line gives nothing`, at the branch's last statement, or its empty block. Hint: `end it on the value it gives, or on return, break, continue or fail(…)`.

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
- Loop variables are new in each iteration and cannot be assigned. A loop variable takes no name already in scope: not a local, parameter or local definition around the loop, a top-level name of the package, a name the file imports or a prelude function (§4.3, §12.6).
- Every loop is bounded: there is no `while` and no condition-only `for`. Poll with `for _ in 0..<n { … time.sleep(…) }`.
- A `for` runs only inside a proc or a slot.

<!-- validate: steps -->
```afk
sites := { blog: "/srv/blog", "web-ui": "/srv/web ui", "日本": "/srv/日本" }
for name, dir in sites {
  $ echo #{name} #{dir}
}
for i, check in ["cargo fmt --check", "cargo test --workspace"] {
  $ echo #{int.to_str(i)} #{check}
}
for attempt in 1..<4 {
  $ echo attempt #{int.to_str(attempt)} of 3
}
```

The sites print in the order `blog`, `web-ui`, `日本`.

**Errors**

- ``a `for` binds one or two names``. Hint: ``` `for v in xs` binds each item; `for i, v in xs` puts the index or key first ```.
- `cannot iterate an int`. Hint: `a for iterates a list, a map or a range such as 0..<n`.
- `a range binds one name`. Hint: `bind one name: for i in …`.
- `expected int, found str`, for a range bound. Hint: `write 3 without quotes`.
- `"<name>" is already declared`, for `for key, key in …`. Hint: `rename one`.
- `` `<name>` is already <what> ``, for a loop variable that takes a name already in scope (§4.3).
- `cannot assign to loop variable "<name>"` (§4.4), and `cannot iterate a list[str]?, which may be nil` (§2.6).
- ``a `for` runs only inside a proc or a slot``, at the top level. Hint: `write each definition out, and put the part they repeat in a proc they call`.
- `` `while` is not a keyword `` (§1.6), and `` `..` is not an operator `` (§1.7).

### 4.7 `break` and `continue`

- `break` leaves the innermost `for`.
- `continue` ends the innermost `for`'s iteration and goes on with its next.
- Each is a statement of a `for` only, and never leaves a `parallel` branch (§4.11), a `parallel for`'s body included, whose `for` is the branch.
- Code after a `break` or a `continue` in the same block never runs, which is a warning.
- The rest of a block after `if x == nil { continue }` or `{ break }` with no `else` sees `x` narrowed (§2.6), as after `{ return }`.

<!-- validate: steps -->
```afk
for attempt in 0..<5 {
  match sh("curl -fsS https://afkd.sh/") {
    Ok(_) => break
    Err(_) => {}
  }
  $ echo attempt #{int.to_str(attempt)} failed — retrying
  time.sleep(30s)
}
```

A `continue` skips the rest of one iteration. Here a blank line or a comment in the hosts file is passed over, and every other host is reached:

<!-- validate: steps -->
```afk
for line in (fs.read_file("hosts.txt") |> ok ?? "") |> str.lines {
  host := line |> str.trim
  if host == "" || host |> str.starts_with("#") {
    continue
  }
  $ ssh #{host} uptime
}
```

**Errors**

- `break outside a for`. Hint: `remove it: break ends the innermost for`.
- `continue outside a for`. Hint: `remove it: continue goes on with the innermost for's next iteration`.
- `break cannot leave a parallel branch` and `continue cannot leave a parallel branch`. Hint: `a branch ends at the end of its block; skip the rest with if`.
- Warning: `code after break never runs`, with the note `break leaves the loop here`, and `code after continue never runs`, with the note `continue goes on with the next iteration here`.

### 4.8 `return`

```text
return_stmt = 'return' [ value { ',' expr } ]
```

- In a proc that declares `-> T`, the body's last expression is the value the proc returns (§4.1): a body that ends on an expression of type `T`, or on an `if … else`, a `match` or a `with` whose blocks give one, returns it. `return value` leaves the proc early with a value of type `T`. Every path through the body ends on its value, a `return` or a statement that is a call typed `!`, `fail(…)` or a call of a proc that returns `!` (§4.9). A `for` loop never counts as ending a path, since it may run zero times; a `with` block that ends its path does.
- Only a value counts. A last line that gives no value, a call that returns nothing or a `$` line, is an error, and a `$` value is returned with `return $ cargo test`.
- `afk fmt` drops the `return` of a `return value` that ends a proc's body, and of each one that ends a block of a last `if … else`, `match` or `with`, so the repo writes one form. It drops the bare `return` that ends a declared (`::`) proc that returns nothing, in the same places, and keeps its comments. It keeps an early `return`, `return a, b`, `return $ …`, a slot's `return`, and `return { … }`, whose map would read back as a block. `afk lint` reports each `return` it drops as `needless-return` (§16.4).
- In a proc that declares `-> A, B`, `return a, b` gives exactly that many values, in order, each of its type, and the body still ends with one: its last expression is a statement, as in a proc without `-> T`. A multi-value call's values are not spread: `return f()` gives one value.
- In a proc without `-> T`, `return` alone ends the proc early.
- In a slot, `return` alone ends the slot early, with success. A slot returns no value.
- A proc that declares `-> !` has no `return` at all, bare or with a value (§6.1).
- The value may be a `$` command, `return $ cargo test` (§4.10).
- Code after a `return` in the same block never runs, which is a warning.

<!-- validate: decl -->
```afk
Decision :: enum { Go, Stop }

decide :: proc(ready: bool) -> Decision {
  if ready {
    return Go
  }
  Stop
}

split :: proc(line: str) -> str, str {
  return line, "日本 ✓"
}

version :: proc() -> str {
  with git.worktree("origin/master") {
    match fs.read_file("VERSION") {
      Ok(text) => text
      Err(err) => fail("no VERSION: #{err.message}")
    }
  }
}
```

**Errors**

- `proc "<name>" can reach its end without returning <type>`, at the body's closing brace. Hint: `end the body on its value, or every path with return or fail(…)`, or, for a proc that returns several values, `end every path with return or fail(…)`.
- `proc "<name>" returns <type>, but its last line gives nothing`, at a last line that is a call returning nothing or a `$` line. Hint: `end the body on <a type>, or return one with return …`, as in `end the body on an int, or return one with return …`.
- `return gives 1 value, but proc "<name>" returns 2`. Hint: `give one value per return type, comma-separated: (str, int)`.
- `return needs 2 values: (str, int)`, for a bare `return`. Hint: `return them comma-separated: return …, …`.
- `proc "<name>" declares no return type, so return takes no value`. Hint: `declare one with -> T after the parameters`, or, for several values, `declare them with -> A, B after the parameters`.
- `a slot returns no value`. Hint: ``a slot returns nothing: write `return` alone, keep the value in a local, or `fail(reason)` ``.
- `expected str, found int`, for a value of another type, a `return`'s or the body's last expression, with the note `<proc> returns str`.
- `return cannot leave a parallel branch`. Hint: `return after the parallel`.
- Warning: `code after return never runs`, with the note `return ends the proc here`, or `the slot`.

### 4.9 `fail`

`fail(reason)` ends the run with a fault carrying `reason`, any `str` expression. `fail()` uses the reason `failed`.

- `fail` is a prelude function, `fail(reason: str = "failed") -> !`, and the checker knows it never returns. A `fail(…)` statement ends a path as `return` does (§4.8), and the rest of a block after `if x == nil { fail(…) }` sees `x` narrowed (§2.6).
- Its type is `!`, the type of an expression that never gives a value, and `!` fits every type. So `fail(…)` stands wherever a value is expected: an argument, a list or map item, a side of an operator, a condition, a `return` value, an interpolation, a typed local's value, and the fallback of `??` (§3.5). Where it meets another type the result is that type, so `m[k] ?? fail("missing")` is a plain `T`.
- It runs only when it is reached: `??` evaluates its right side only on `nil`, and `&&` and `||` short-circuit. As the right side of `??` in a constant, a setting or a plugin config file, it runs at load and fails the load instead (§5.2). Only a statement that is a call typed `!`, a `fail(…)` or a call of a proc that returns `!`, ends a path; one inside an expression does not.
- Nothing gives `fail(…)` a type to bind, so `x := fail()`, `a, b := fail()` and `_ = fail()` are errors.
- A proc may declare `-> !` (§6.1). A call of it is typed `!` as `fail(…)` is: it stands wherever `fail(…)` stands, ends a path as a `fail(…)` statement does, and has no value to bind.
- A fault runs every enclosing `with` scope's teardown (§4.12), cancels the other branches of a `parallel` (§4.11), and ends the run faulted. A proc's caller cannot catch it.
- Code after a `fail(…)` statement in the same block never runs, which is a warning.

<!-- validate: decl -->
```afk
prompt :: proc(name: str) -> str {
  match fs.read_file("prompts/#{name}") {
    Ok(text) => text
    Err(err) => fail("cannot read #{err.path}: #{err.message}")
  }
}

pick_branch :: proc(state: map[str, str], approved: bool) -> str {
  if !approved { fail() }
  state["branch"] ?? fail("no branch in the state — 状態にブランチなし")
}
```

**Errors**

- `` `fail` is a call, not a keyword ``, for `fail "reason"` or a bare `fail`. Hint: `write fail("reason")`, or `write fail()`.
- `<callee> never returns, so it has no value to bind`, for `fail(…)` or a call of a `-> !` proc, its callee as written. Hint: `call it on a line of its own: fail()`, with its argument.
- `this never gives a value, so there is none to bind`, for a value typed `!` that is no call, such as `-fail()`. Hint: `end the path on a line of its own, as in fail(…)`.
- Warning: `code after fail(…) never runs`, with the note `fail(…) ends the run here`, and `code after die(…) never runs`, with the note `die(…) ends the run here`, after a call of a `-> !` proc.
- Fails the run with the reason, or with `failed`.

### 4.10 Shell lines

```text
shell_line  = '$' command
shell_value = '$' command                    (the whole right side of ':=', '=' or 'return')
command     = raw text to the end of the line, continued past a trailing '\'
```

A line that starts with `$` runs the rest of the line as a shell command. It is the everyday way to run one.

- **As a statement.** A `$` line on its own yields nothing. A non-zero exit, a kill by a signal, or its timeout fails the run: it is the one statement that fails the run on its command's failure (§4.13). It is bounded by `sh`'s default timeout, 10 minutes.
- **As a value.** After `:=`, `=` (`_ =` included) or `return`, a `$` command is the whole right side, and its value is the `result[afkd.Process_Result, afkd.Process_Error]` that `sh` returns (§2.8). It runs as `sh` does, with its defaults: stdout and stderr are captured, the output still reaches the run's log, and it is stopped after 10 minutes. Its failure does not fail the run, as no call's does.
- **Nowhere else.** A `$` anywhere else is an error at the `$`: in a condition, in an argument, in an operand as in `x = x + $ ls`, or in a statement that does not start its line, as in `a := 1; b := $ ls` or `if ok { r := $ make }`.
- **The raw rest of the line.** Everything after the `$` and its blanks, to the end of the line, goes to `/bin/sh -c` as written, with no quotes and no escapes. `//`, `/*`, `;`, `#` and `}` there are the shell's, so a `$` command always ends its line, and no code can follow it on that line.
- **Quoted interpolation.** `#{x}` on a `$` line inserts its value quoted for the place it stands in, so the command gets exactly the text it holds, whatever that is: spaces, a `;`, quotes, a `$(…)`, line breaks, nothing at all. Outside quotes it is shell-quoted as exactly one argument. Inside the line's own `"…"` it is text of that quoted word, with a `\` before each `$`, backtick, `"` and `\` of the value, so `$ notify "tests failed: #{e.message}"` passes one argument. Inside `'…'` it is text of that word too, with each `'` of the value written `'\''`. Where a quoted value could still run, a `#{…}` is an error: inside `$(…)`, `${…}`, `$[…]`, backticks, `$'…'` or `$"…"`; right after a `\` that escapes it, a `$`, or a `$name` inside `"…"`; after a `#` that starts a shell comment; and in or after a here-document. So is one after shell text that sh, bash and dash read differently, such as a `case` inside `$(…)`. Shell syntax the command needs, such as globs, pipes and `$VAR`, goes in the line's own text.
- **Continuation.** A `$` line that ends in `\` continues on the next line, and the `\` and the line break reach the shell as they are. It is still one command in one shell, so a `cd` holds for its continued lines but not for the next `$` line.
- **Options.** A `$` line takes none: it runs with `sh`'s defaults (§14.2). A command that needs `timeout`, `detached`, `capture`, `cwd` or `env` is an `sh(…)` or `exec(…)` call, and a statement that must fail the run when its command fails, as a `$` line does, reads the call with `if Err(e) := … { fail(…) }`, as in `if Err(e) := sh("cargo test", timeout=1h, cwd="web", capture=false) { fail("command failed: cargo test (#{e.message})") }`. A `(` right after the `$` is the command's text like any other character, so `$(cd web && make)` is the same command as `$ (cd web && make)`, a subshell.
- **What it starts.** All a command starts belongs to it and is stopped when it ends, times out or is cancelled, as `sh`'s is (§14.2). What is to live on is started with `sh(…, detached=true)`.
- **`sh` for the rest.** A command held in a string, whether a constant, a script over several lines or one built in code, a command where a value stands, in a condition or an argument, and a command that needs options are `sh(…)`'s (§14.2). A command built from data takes its arguments as a list, `exec([ "rm", path ])`, in which each item is exactly one argument. `sh` does not quote: `sh("rm #{path}")` inserts `path` as shell text, and `afk lint` warns at each such `#{…}`, with the safe form to write instead (§16.4).
- **`afk fmt`** writes an `sh("…")` call as a `$` value wherever the two run the same command: the call is the whole right side of `:=`, `=` or a one-value `return`, and its one argument is a plain, one-line string with no `#{…}`. `r := sh("cargo test --workspace")` becomes `r := $ cargo test --workspace`. A bare `sh("…")` statement stays as written, since a `$` line would fail the run where the call does not, and so does a call with options, and every `sh` call in a proc or slot that has a local or a parameter named `sh` anywhere, whose call may be the local's (§12.6). A `$` line is kept as written.

```afk
import "afkd"
import "svc:manual"

ship :: proc(name: str) -> result[afkd.Process_Result, afkd.Process_Error] {
  status := $ git status --porcelain
  match status {
    Ok(s) => {
      if s.stdout != "" {
        fail("dirty tree:\n#{s.stdout}")
      }
    }
    Err(e) => fail("git status: #{e.message}")
  }
  _ = $ docker stop #{name}
  return $ cargo test --workspace
}

deploy :: service(manual) {
  on_run proc(_run) {
    path := "builds/café menu; v2"
    $ rm -f #{path} $AFKD_SCRATCH_DIR/*.ok
    $ cd web && \
      pnpm install --frozen-lockfile && \
      pnpm build
    match ship("web — ウェブ") {
      Ok(_) => {}
      Err(e) => fail("tests: #{e.message}")
    }
    if Err(e) := exec(["./migrate.sh", path], timeout=1h, capture=false) {
      fail("migrate: #{e.message}")
    }
  }
}
```

`rm` and `./migrate.sh` each get `builds/café menu; v2` as one argument, and the shell expands `$AFKD_SCRATCH_DIR/*.ok`. The migration may take up to an hour, and the `if Err(e) :=` fails the run if it fails.

**Errors**

- `` a `$` command must start its line or follow `:=`, `=`, `return` or `=>` ``, at the `$`. Hint: ``the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)` ``.
- `` a `$` line needs a command ``. Hint: ``write the command after `$`, as in `$ make test` ``.
- `` expected an expression, found a `$` line ``, in a struct field's default or a call's argument. Hint: ``the command runs to the end of the line, so nothing can follow it: write `r := $ …` on its own line, or call `sh(…)` ``. At the top level of a file it is `` expected a declaration, found a `$` line ``.
- `$ ls gives one result[afkd.Process_Result, afkd.Process_Error], not 2 values`, for `out, err := $ ls`. Hint: `give it one name and match that: r := $ ls, then match r { Ok(out) => …; Err(err) => … }`.
- `expected str, found result[afkd.Process_Result, afkd.Process_Error]`, for a `$` value where another type goes.
- `` a `$` line cannot tell how to quote #{x} <where> ``, at the `#{…}`, for one where a quoted value could still run. Each `<where>` has its hint, `#{x}` in it being the `#{…}` as written:
  - `` inside `$(…)` `` and `inside backticks`: ``set a shell variable to it first and read that inside, as in `$ v=#{x}; echo "$(basename "$v")"` ``.
  - `` inside `${…}` ``: ``set a shell variable to it first and read that inside, as in `$ v=#{x}; echo "${v%.txt}"` ``.
  - `` inside `$[…]` ``: ``set a shell variable to it first and read that inside, as in `$ v=#{x}; echo "$((v + 1))"` ``.
  - `` inside `$'…'` `` and `` inside `$"…"` ``: ``write the text in plain '…' or "…" quotes, where a `$` line quotes the value for the quote it stands in``.
  - `` right after a `\` ``: ``drop the `\`: a `$` line quotes the value for where it stands, so nothing in it needs escaping``.
  - `` right after a `$` ``: ``write the `$` as `\$` for a literal one, as in `\$#{x}`: a `$` before the value would read it as a variable``.
  - `` right after a `$name` inside `"…"` ``: ``write the name in braces, as in `"${name}#{x}"`: a value that starts with a letter, a digit or `_` would run on into the name``.
  - `` after a `#` that starts a shell comment ``: ``move it before the comment's `#`: the comment ends at the first line break, in the value or on the line, and what follows runs as a command``.
  - `in or after a here-document`: ``set a shell variable to it before the `<<` and read that in the body, as in `$ v=#{x}; cat <<E` with `$v` in it: the body expands what it holds``.
- Fails the run with `command failed: <command> (<why>)`: `(exit status 2)`, `(killed by SIGTERM)`, the signal's name, `(timed out after 10m)`.

### 4.11 `parallel`

```text
parallel_stmt = 'parallel' [ '(' 'max' '=' expr ')' ] ( block | for_stmt )
```

- `parallel { … }` runs each statement directly in its block as a branch. A bare block is one branch.
- `parallel for …` runs each iteration as a branch.
- `parallel(max=N)` runs at most `N` branches at once, `N >= 1`, starting them in written or iteration order. Without `max`, every branch starts at once.
- The statement ends when every branch has. A branch fails only when something in it faults (§4.13): a `$` line, a `fail(…)`, a failed proc or a run-time fault. A call whose failed value it drops does not fail it.
- The first branch to fail cancels the rest, and the statement fails, which fails the run. Running commands get SIGTERM, then SIGKILL after 10 seconds, and agents are stopped.
- A branch reads the outer locals as they were when it started. It never assigns one, nor passes one `mut` to a call (§3.7); a local it declares with `:=` is its own.
- `return`, `break` and `continue` never leave a branch.
- A `parallel` where a value stands gives its branches' values, so a result comes out of a branch without a file. `parallel { … }` gives one value per branch, in written order, each of its branch's own type: a statement branch's expression, or a bare block's last expression (§4.1). `parallel for …` gives a `list[T]` of its body's last expression, in the loop's order, whatever order the iterations end in. `max`, failing, cancelling and the outer-locals rule are as for the statement.
- Two or more branches are a multi-value: they stand only where a multi-value call stands (§4.3), on the right of `a, b := …`, `a, b = …` or `_ = …`, with exactly as many names as branches. One branch is an ordinary value, where an expression stands, and an empty `parallel {}` gives no value. `return parallel { a; b }` is not spread into several values, as `return g()` is not.
- A branch of a `parallel` whose value is used gives a value: a `$` line gives none, so a branch that must run one ends on the value it gives, in a bare block.
- A `parallel` that starts a line is a statement and gives nothing, even as the last line of a block whose value is used. Write `x := parallel …` or `return parallel …` to use its value; `afk fmt` keeps that `return`.

<!-- validate: steps -->
```afk
parallel {
  $ cargo clippy -- -D warnings
  {
    $ pnpm install --frozen-lockfile
    $ pnpm build
  }
}
sites := ["blog", "web-ui", "日本語サイト"]
parallel(max=2) for site in sites {
  match exec(["./deploy.sh", site], timeout=15m) {
    Ok(_) => {}
    Err(r) => fail("#{site}: #{r.message}")
  }
}
```

A `parallel` gives its values where one stands. The first branch below is a statement branch's expression, the second a bare block whose last line gives the value; the `for` gives one string per site, in the order of `sites`:

<!-- validate: steps -->
```afk
version, notes := parallel {
  fs.read_file("VERSION") |> ok ?? "0.0.0"
  {
    $ make notes
    fs.read_file("NOTES.md") |> ok ?? "リリースノートなし"
  }
}
sites := ["blog", "web-ui", "日本語サイト"]
pages := parallel(max=2) for site in sites {
  fs.read_file("#{site}/index.md") |> ok ?? ""
}
$ echo #{version} #{int.to_str(len(notes))} #{int.to_str(len(pages))}
```

**Errors**

- `` `parallel` takes only `max=N` ``. Hint: ``` `parallel(max=2) { ... }` runs at most two branches at once ```.
- `max must be at least 1, not 0`. Hint: `give max 1 or more, or drop it to start every branch at once`. A `max` known only at run time fails the run with the same message, before any branch starts.
- `a parallel branch cannot assign <name>, declared outside it`, with a note at the declaration, also for a `mut` argument that names the outer local. Hint: `declare a local in the branch with :=, or assign after the parallel`.
- `return cannot leave a parallel branch`, `break cannot leave a parallel branch` and `continue cannot leave a parallel branch` (§4.7, §4.8).
- `branch <n> of this parallel gives no value`, at the branch's last line, for a branch of a `parallel` whose value is used that ends on a `$` line or a call that returns nothing. Hint: `end the branch on the value it gives, or use the parallel as a statement`.
- `the body of this parallel for gives no value`, at the body's last line, for a `parallel for` whose value is used. Hint: `end the branch on the value it gives, or use the parallel as a statement`.
- `parallel gives <n> values, where <m> names take them`, at the `parallel` keyword, for a destructuring with another number of names than branches. Hint: `destructure them first, one name per value: a, b := parallel { … }`.
- `parallel gives <n> values, where one value is expected`, at the `parallel` keyword, for a `parallel` of no branch or of two or more where one value stands, as in `x := parallel { … }`, an argument or a `return`. Same hint.

### 4.12 `with`

```text
with_stmt = 'with' expr block
```

`with` runs a block inside a scope: its setup runs before the block, and its teardown after it, always.

- `with` takes exactly one expression of type `afkd.Scope`, then a block. An `afkd.Scope` comes only from a withable, and is valid only directly after `with`: a withable as a statement, assigned or passed is an error.
- `with` takes a call of a config's own proc that returns `afkd.Scope`, as it takes a built-in's (§5.1). The call runs first, so the proc's body is the setup; then the block runs; then the `cleanup: proc()` held in the `afkd.Scope { … }` the proc gave (§14.6). No keyword is new, as the first example below shows.
- When only the cleanup fails, the run fails with the cleanup's fault, so a cleanup that must not fail the run reads its own results, as in `_ = $ docker stop #{name}`. When both the block and the cleanup fail, the run fails with the block's fault, and the cleanup's is written to the run's log, `the scope's cleanup failed too: …`.
- A setup that fails before the proc gives its `afkd.Scope` runs no block and no cleanup, and fails the run as any failed proc does.
- A call of such a proc is valid only directly after `with`, as a built-in's is, and so is the `afkd.Scope { … }` literal, only as the value such a proc gives (§14.6): the proc itself is no value, so it is not assigned, passed or bound with `fn.partial`.
- The withables are the prelude's `queue(q)`, which runs the block on one place of lane `q` (§9.4); the prelude's `unqueue(q)`, which gives back the run's place on lane `q` for the block and takes it again after (§9.4); `fs.temp_dir()`, which makes a new directory under the run's scratch dir, moves the current directory into it, and removes it at teardown; `fs.lock(path)`, which holds an exclusive lock on the file `path` for the block; `git.worktree(rev)`, which cuts a throwaway worktree from `rev`, moves the current directory into it, and removes it and its branch at teardown; `env.vars(vars)`, which overlays environment variables for child processes; the withables a plugin declares (§13.8); and a config's own proc that returns an `afkd.Scope` (§5.1, §14.6). Their parameters are §14.2's, §14.3's, §14.4's and §14.5's, and a config's own proc's are its own.
- Teardown runs when the block ends for any reason: success, `return`, `break`, `continue`, `fail(…)`, a failure of the run, a timeout or a stop. A config's own cleanup runs it innermost first when scopes nest (§17.6), and as any code does under a drain: a stop that has landed, an abandon included, does not cut its commands short, each is bounded by its own timeout, and `afkd.is_stopping()` reads `true` in it then.
- A `with` where a value stands is a value: its block's value (§4.1), given once its teardown has run. `version := with git.worktree("origin/master") { ok(fs.read_file("VERSION")) ?? "" }` reads the file inside the worktree, and the worktree is gone by the time `version` holds it.
- Scopes nest, and an inner scope sees the outer ones: jails meet (§8.2), env overlays stack with the inner value winning, and the current directory moves into a worktree or a temp dir. A plugin the daemon starts for a `jailed` block is the exception: a variable that only an `env.vars` inside the block sets reaches it only where the jail's `env` lists it (§8.2).
- Everything called inside the block runs in the scope, procs and agent calls included.
- A block is confined by `jailed`, not by `with` (§8.2): the prelude has no `jail` function, so a `with` that calls one is an unknown name.
- When every slot of a service is wrapped whole in the same `jailed` block or `with env.vars(…)`, it is an error: the service's own `jail` or `env` setting does that (§10.2). Wrapping only some slots stays legal.
- When a service's `on_run` is wrapped whole in one `with queue(…)`, it is an error: the service's own `queue` setting puts every run on the lane (§9.2). It stays legal when the service's `queue` names another lane, which holds both lanes for the whole run, and in `on_start` and `on_stop`, which never take the service's lane.

A config's own withable starts a container for a block and always stops it after:

<!-- validate: decl -->
```afk
mongo :: proc(port: int) -> afkd.Scope {
  name := "mongo-#{int.to_str(port)}"
  $ docker run -d --rm --name #{name} -p #{int.to_str(port)}:27017 mongo:7
  afkd.Scope{
    cleanup: proc() {
      $ docker stop #{name}
    },
  }
}

tested :: proc() {
  with mongo(27_017) {
    $ yak test
  }
}
```

```afk
import "std:env"
import "std:git"
import "svc:manual"

repo_jail :: jail {
  read_write "/srv/app"
}

deploy :: service(manual) {
  on_run proc(_run) {
    with git.worktree("origin/master") {
      $ cargo build --release
      jailed repo_jail {
        with env.vars({ DEPLOY_ENV: "staging", REGION: "東京" }) {
          if Err(e) := sh("./deploy.sh", timeout=15m, capture=false) {
            fail("command failed: ./deploy.sh (#{e.message})")
          }
        }
      }
    }
  }
}
```

**Errors**

- `with takes an afkd.Scope, found <type>`. Hint: `with enters a scope, such as queue(…), unqueue(…), fs.temp_dir(…), fs.lock(…), git.worktree(…) or env.vars(…)`.
- `an afkd.Scope is valid only directly after with`. Hint: `enter it: with git.worktree("origin/master") { … }`; for a call of a config's own proc, `enter it: with mongo(1) { … }`.
- `an afkd.Scope is valid only directly after with`, for a proc that returns an `afkd.Scope` named as a value (`f := mongo`, `fn.partial(mongo, port=1)`). Hint: `call mongo there: with mongo(…) { … }`. For an `afkd.Scope { … }` literal that is not the value of such a proc: `give it as the value of a proc that returns afkd.Scope, and call that proc after with` (§14.6).
- `` expected `{`, found `,` ``, for two scopes after one `with`: nest them instead.
- `expected afkd.Queue, found afkd.Jail`, and the like, for a withable's argument of the wrong type.
- `unknown name "jail"`, for a `with` that calls the prelude's `jail`, which is no function now: a block is confined by `jailed` (§8.2).
- `every slot of service "<name>" runs inside the same jailed <jail>`. Hint: `use the service's jail setting, which applies the jail to every slot`. For `env.vars(…)` the hint is `use the service's env setting, which applies the env overlay to every slot`.
- `every run of service "<name>" runs inside queue(<lane>)`. Hint: `write queue <lane> on the service, which puts every run on the lane`, or, when the service's `queue` already names that lane, `remove the with: the service's queue setting already puts every run on <lane>`.
- `the with is used as a value, but its last line gives nothing`, at the block's last statement, or its empty block. Hint: `end it on the value it gives, or on return, break, continue or fail(…)`.

### 4.13 Failure rules

**No call fails the run by itself.** A call that can fail returns its failure as a value, wherever the call stands: a `result[T, E]` (§2.13), a `result[nil, E]` when it gives nothing, as a write (§2.9) and an action (§13.5) do. A program's run (`sh`, `exec`, `git.fetch`, a `$` value) is a `result[afkd.Process_Result, afkd.Process_Error]` (§2.8), and an agent call's reply a result too (§7.3). A proc that returns one of these is a call like any other. The run goes on, and the caller decides what a failure means:

| Use | On failure |
| --- | --- |
| Read: `match sh("cargo test") { … }`, `match fs.make_dir(p) { … }`, `ok(fs.read_file(p)) ?? ""` | the `Err` arm runs, or the fallback is the value; the run goes on |
| Assigned: `r := sh("cargo test")`, `r := $ cargo test`, `made := fs.make_dir(p)` | read the result later with `match` or `ok(…) ??` |
| Dropped: `_ = $ make lint`, `_ = afkd.stop("develop", wait=true)` | the value and its failure are dropped |
| Passed, returned or stored: `report(sh("cargo test"))`, `return $ cargo test`, `[ sh("make") ]` | the receiver decides |
| On its own: `sh("make lint")`, `ask builder(task)`, `afkd.stop("develop", wait=true)` | a load error: a result nobody reads is refused, so write `_ = sh(…)` to drop its value and its failure on purpose (§4.2) |

**What fails the run:**

- a `$` line on its own (§4.10) that exits non-zero, is killed by a signal, or times out;
- `fail(…)` (§4.9);
- a proc whose body failed: a proc's failure reaches its caller, which cannot catch it;
- the run-time faults: a write to an index out of range, `xs[i] = v` or a `mut xs[i]` argument, `list.push` onto a missing map key, a division by zero, an integer, float or duration overflow, `int(x)` of a float outside the int range, a `parallel` `max` below 1, and a proc call past the depth limit (§6.3); and the faults a function lists with it: `sh`'s (§14.2), the `fs` withables' (§14.3), `git.worktree`'s (§14.4), `env`'s (§14.5), `afkd`'s (§14.6), `time`'s (§14.8), `math`'s (§14.15), `csv`'s (§14.16), `net`'s (§14.17), `rnd`'s (§14.20), `claude.session`'s (§14.23), and a plugin's (§2.10, §13.5, §13.8).

A timed-out call is a failed result like any other: only a `$` line on its own turns it into a failed run. A missing key read and an index read past the end of a list are `nil`, not a failure.

**Calls that return a result.** A call that can fail and gives a value returns a `result[T, E]` (§2.13): `Ok` of the value, or `Err` of its package's error.

| Call | Returns |
| --- | --- |
| `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat`, `fs.sha256` | `result[str, fs.Error]`, `result[list[str], fs.Error]` for the two listings, `result[fs.Stat, fs.Error]`, `result[str, fs.Error]` |
| `git.is_merged`, `git.rev_parse`, `git.current_branch`, `git.is_clean`, `git.changed_files` | `result[bool, git.Error]`, `result[str, git.Error]`, `result[str?, git.Error]` (`nil` on a detached head), `result[bool, git.Error]`, `result[list[str], git.Error]` |
| `afkd.get_capacity` | `result[int, afkd.Daemon_Error]` |
| `time.parse` | `result[time.Time, time.Error]` |
| `int.from_str`, `float.from_str`, `bool.from_str` | `result[int, int.Error]`, `result[float, float.Error]`, `result[bool, bool.Error]` |
| `json.decode` | `result[T, json.Error]` for `json.decode[T](text)` |
| `re.match`, `re.find_all`, `re.replace` | `result[bool, re.Error]`, `result[list[str], re.Error]`, `result[str, re.Error]` |
| `csv.decode`, `csv.decode_rows` | `result[list[map[str, str]], csv.Error]`, `result[list[list[str]], csv.Error]` |
| `net.http_get`, `net.http_post`, `net.http_request` | `result[net.Http_Response, net.Http_Error]` |
| a call to an agent or a session (§7.3) | `result[T, claude.Error]` and `result[T, codex.Error]`, `T` its reply type; for a plugin's worker kind `result[<leaf>.Reply, <leaf>.Error]`, or `result[str, <leaf>.Error]` when its manifest declares no reply fields |
| a plugin action whose manifest names a handle type as its `returns` (§13.5) | `result[<leaf>.<Handle>, <leaf>.Error]`, such as `result[telegram.Message, telegram.Error]` |
| a plugin action whose manifest names a list of a handle type as its `returns` (§13.5) | `result[list[<leaf>.<Handle>], <leaf>.Error]`, such as `result[list[tracker.Issue], tracker.Error]` |
| a plugin action whose manifest names any other type as its `returns` (§13.5) | `result[T, <leaf>.Error]` of that type, such as `result[list[str], tracker.Error]` or `result[helpdesk.Account, helpdesk.Error]` |


Read one with `match` (§4.14), which runs the `Ok` or the `Err` arm, or with `ok(r) ??` (§3.5), which gives the `Ok` value or the fallback and drops the error where it shows. A result is one value: it does not destructure, and where its `T` is expected it is the ordinary type error. A call that gives nothing, such as `fs.make_dir` or `git.push`, returns a `result[nil, E]`, read the same way.

<!-- validate: steps -->
```afk
match sh("make lint", timeout=20m) {
  Ok(_) => {}
  Err(r) => fail("lint: #{r.message}")
}
match fs.make_dir("cache/日本", parents=true) {
  Ok() => {}
  Err(err) => fail(err.message)
}
match ask builder("Implement task/README.md — 実装して") {
  Ok(_) => {}
  Err(e) => fail("builder: #{e.message}")
}
_ = afkd.stop("develop", wait=true, timeout=2h)
match git.is_merged("HEAD", into="origin/master") {
  Ok(merged) => {
    if !merged { fail("the push did not land") }
  }
  Err(git_err) => fail("cannot tell: #{git_err.message}")
}
```

**Errors**

- `<call> gives one <type>, not <n> values`, for a destructured call that returns a result (§4.3). Hint: `match it: match fs.read_file(p) { Ok(text) => …; Err(err) => … }`.
- `result[bool, git.Error] values cannot be compared`, for `== nil` and `!= nil` on a call that returns a result (§2.13). Hint: `read a result with match, or drop the error where it shows: ok(git.is_merged(…)) ?? …`, the call as written.
- `expected bool, found result[bool, git.Error]`, for a call that returns a result where its value is expected, and `a condition is a bool, found result[bool, git.Error]` (§2.13).
- Fails the run: `index 5 is out of range for a list of 2 items`, for a write or a `mut` place, never a read (§3.6), `no key "gone"`, `division by zero`, `integer overflow`, `float overflow`, `duration overflow`, `int: <x> is outside the 64-bit integer range`, `max must be at least 1, not 0`, and `is_even() nests 257 calls deep, past the limit of 256` (§6.3). A function's own faults are listed in its section.

### 4.14 `match`

```text
match_stmt = 'match' expr '{' { arm term } '}'
arm        = pattern [ 'if' expr ] '=>' [ newline ] ( statement | block )
pattern    = name [ '(' place { ',' place } [ ',' ] ')' ] | [ 'mut' ] name | '_'
place      = [ 'mut' ] name | '_' | literal
literal    = string_lit | int_lit | bool_lit | nil_lit | '[' ']' | '{' '}'
```

`match` runs the first arm whose pattern takes its value, a `result[T, E]` (§2.13) or an enum value (§2.4). Arms stand one per line, or separated by `;`, as `match r { Ok(_) => io.println("known"); Err(_) => io.println("unknown") }`.

- A value that may be `nil` is not matched: a `T?` is refused before any arm is judged, `cannot match a Level?, which may be nil`, so narrow it first, `match maybe ?? Low { … }`. A `match` that leaves a case of its enum or result with no arm and has no `_` or last-arm name is a load error, `match does not cover <cases>`, naming each case it misses.
- On a result, `Ok(v)` takes a result that worked, binding `v` to its `T`, and `Err(e)` one that did not, binding `e` to its `E`: each member carries one value, so each pattern has one place. `_` in place of the name binds nothing. On a `result[nil, E]`, `Ok` carries no value, so its pattern has no place: `Ok()` takes a result that worked.
- On an enum, a member written `Low` takes that member. A member that carries values (§2.4) is written with one place for each, in order: `Failed(why, code)` binds each value to its place's name, and `_` in a place binds nothing, as in `Failed(why, _)`. Two places of one pattern bind no name twice.
- A place may be a literal: a plain string, an int, `true` or `false`, `nil`, the empty list `[]` or the empty map `{}`, as in `Ok("done")`, `Failed(_, 1)` and `Ok(nil)`. The arm takes the value when the member matches and each literal place equals what the member carries there, by §3.3's `==`. A float, a duration, a negative int, a string with `#{…}` and a list or map with items are no literal places: bind the value and test it in the arm.
- Arms are tried top to bottom, so a literal arm above the arm for the same member takes its values first: `Ok([]) => …` above `Ok(w) => …` runs for an empty list and `Ok(w)` for every other.
- A literal arm covers nothing, so a member whose only arms hold literals still needs an arm without them, or `_`. Such an arm may come after the literal ones; before them, it takes every value, and they are a second arm for the case.
- An arm may take a guard, `if <condition>` between its pattern and its `=>`, as in `Ok(c) if len(c) > 3 => "many"`. The guard is a condition (§4.5), so it is a `bool`; it sees the names its pattern binds, besides what the arm's statement sees, and no other arm's. The arm runs only when its pattern takes the value and the guard holds; otherwise matching goes on with the next arm, one of the same member included.
- A guard runs only once its pattern has taken the value, so `Err(e) if e.message != "" => …` never runs its guard for an `Ok`. Arms are still tried top to bottom.
- A guarded arm covers nothing, as a literal arm does, so a member whose only arms are guarded still needs an arm without a guard, or `_`; a guarded `_`, or a guarded name that binds the value whole, takes no case and an arm after it is reachable. An unguarded arm after a guarded arm of the same member is no error. A guarded arm after an unguarded arm of the member is a second arm for the case. A guard does not narrow what the arm's statement reads.
- `_` alone takes every case no arm above it names, and is the last arm.
- A name alone, as in `e => e`, is the member of that name when the matched type has one: `Low` on a `Level`, `Ok` and `Err` on a result. In the last arm, a name that is none of the matched type's members, and none of any enum the file sees, takes every case no arm above it names, as `_` does, and binds the matched value whole, typed as the value after `match`: a `result[T, E]` on a result, the enum on an enum. The name is a local, so it is lower_snake (§1.5): a member misspelled in the last arm, `Hgh` for `High`, is `local "Hgh" is not lower_snake`, not a catch-all. `mut e => …` lets the arm change it, and binds the value wherever it stands, so an arm after it is an error. A name above the last arm that is no member is the error a word that names none gets, `<enum> has no member "<name>"`. `mut` before a member's name is an error, as it binds nothing.
- Each name an arm binds is a local of that arm, under §4.3's rule that a local takes no name already in scope: not one of a local, parameter or local definition around it, of the package, of an import or of the prelude. Two arms may each bind the same name.
- A name an arm binds is immutable as any local is (§4.3). `mut` before it, `Ok(mut v) => v = v + 1`, lets the arm change it. `mut` before `_`, before a literal, or before a member with places, as in `mut Ok(v)`, binds nothing and is an error.
- Every case is covered: a case no arm takes, an arm after `_` or after a name that binds the value whole, and a second arm for one case are each an error. A `_`, or a name, that takes nothing left is allowed.
- A `match` each of whose arms ends its path, with `return`, `break`, `continue` or a call typed `!` such as `fail(…)`, ends the path as they do (§4.8), so a proc needs no `return` after it, and code after it never runs, which is a warning.
- An arm's statement may be a `$` line (§4.10) when the arm starts its line.
- An arm whose `=>` ends its line takes its one statement from the next line, whatever it is: an `if`, a call, a literal, a `{ … }` block or a `$` line. The arm after it starts at the next pattern. The statement has to start on the very next line: a blank line or a comment line between is an error, as is a `}` or the end of the file there. A comment that ends the `=>`'s own line is allowed, `Ok(c) => // the first card`; a `/* … */` that spans lines counts as the line break, and the lines inside it count for nothing, so `Ok(c) => /* a⏎ b */ v` and `Ok(c) => /* a⏎ b */⏎ v` both take `v` from the next line, and `afk fmt` prints the second. `afk fmt` keeps the value on the next line, one step past the pattern, and does not join it to the `=>`.
- A `match` where a value stands is a value: the value of the arm that runs, an arm's `=> v` or the last expression of its `=> { … }` block (§4.1), all of one type: `lane := match r { Ok(v) => v; Err(_) => 0 }`. With no type from the context, arms that give one type `X` and `nil`, or `X` and `X?`, in any order and any number, give an `X?`; arms of two other types are `expected <first>, found <later>`, and a typed local, a parameter or a return type gives each arm its type. An arm that ends its path with `return`, `break`, `continue` or `fail(…)` gives no value and fits beside the others, so `Err(e) => fail(…)` stands next to `Ok(v) => v`.
- `match` is a keyword where a statement starts and no `::`, `:=`, `=`, `:`, `,`, `.` or an `<op>=` follows it, and where a value stands and a value follows it, but not a `(` that touches it. Elsewhere it is a name: fswatch's `match` setting (§11.6) and `re.match` (§14.14) keep the word. It is reserved, so `match := 1` is an error.
- To read a single case, with no arm for the rest, an `if` takes one pattern and binds its names: `if Err(e) := r { … }` (§4.5).
- `afk fmt` puts each arm on a line of its own, and keeps the comments between arms.

<!-- validate: decl -->
```afk
Level :: enum { Low, Medium, High }

lane_of :: proc(name: str) -> result[int, str] {
  if name == "ops" {
    return Ok(1)
  }
  Err("no lane named #{name}")
}

route :: proc(name: str, level: Level) -> int {
  match level {
    Low => $ echo "calm — 平穏"
    Medium => io.println("watch #{name}")
    _ => {
      io.println("page the owner about #{name}")
      $ echo paged
    }
  }
  match lane_of(name) {
    Ok(lane) => lane
    Err(e) => fail("no lane: #{e}")
  }
}

label :: proc(name: str) -> str {
  lane := match lane_of(name) {
    Ok(v) => v
    Err(e) => fail("lane_of: #{e}")
  }
  "#{name} runs on lane #{int.to_str(lane)}"
}

find_webms :: proc(root: str) -> result[list[str], str] {
  if root == "" {
    return Err("no root — 日本")
  }
  Ok([])
}

webms_of :: proc(root: str) -> int, list[str] {
  webms := match find_webms(root) {
    Ok([]) => return 0, []
    Ok(w) => w
    Err(e) => return 0, [e]
  }
  return len(webms), webms
}

BASE_URL :: "https://example.com/releases"

release_tag :: proc(body: str) -> result[str, str] {
  if body == "" {
    return Err("no tag — 日本")
  }
  Ok(body)
}

latest :: proc(body: str) -> result[str, str] {
  match release_tag(body) {
    Ok(tag) => Ok("#{BASE_URL}/#{tag}")
    e => e
  }
}
```

A guard takes an arm only for some of the values its pattern takes, so the arm after it need not repeat what an `if` in the arm would:

<!-- validate: decl -->
```afk
Card :: struct { title: str }
Board_Error :: struct { message: str }

cards :: proc(limit: int) -> result[list[Card], Board_Error] {
  if limit < 0 {
    return Err(Board_Error{ message: "no board — 日本" })
  }
  Ok([])
}

first_card :: proc(limit: int) -> Card? {
  card: Card? = match cards(limit) {
    Ok(c) if limit > 0 => c[0]
    Err(e) => fail("could not fetch cards: #{e.message}")
    _ => nil
  }
  card
}
```

**Errors**

- `match does not cover <cases>`, at `match`, as in `match does not cover Err` or `match does not cover Medium and High`. Hint: `add an arm for it: Err(e) => …, or _ => … for the rest`, the arm written for the case, `Ok(v)` for `Ok`, or `add an arm for each, or _ => … for the rest`.
- `this arm never runs: _ above takes every case`, for an arm after `_` or after a `mut` name that binds the value whole. Hint: `move _ last, or drop this arm`.
- `<case> has two arms`, as in `Ok has two arms` or `Low has two arms`, with the note `the first is here <place>`. Hint: `merge them into one arm`.
- `<pattern> is not a pattern of a result[T, E]`, as in `Low is not a pattern of a result[int, str]`, for a name that is a member of an enum the file sees, a name with places, and a name above the last arm: none is a pattern of a result. A lower_snake name that is no member of any enum, in the last arm, binds the value whole instead. Hint: `its patterns are Ok(…), Err(…) and _`.
- `<enum> has no member "<name>"`, for a member the enum lacks (§2.4), `Ok(v)` on an enum without an `Ok` among them, and a name with no places that names no member, above the last arm. In the last arm, such a name binds the value whole, and is `local "<name>" is not lower_snake` if it is not lower_snake.
- `"<name>" is a member, so it cannot be bound`, for `mut Low`, as in `mut Low => …` on a `Level`. Hint: `write Low alone to match the member, or bind another name`.
- `cannot match <type>, which may be nil`, as in `cannot match a Level?, which may be nil`. Its hint checks it first or gives a fallback, as §2.6's does.
- `cannot match <type>`, as in `cannot match a str`. Hint: `match takes a result[T, E] or an enum value`.
- `` unexpected `|` before a match arm ``. Hint: `write the arm without it: Ok(v) => v`, the arm as written.
- `` expected the arm's statement after `=>`, found a blank line ``, and the same for `a comment line`, `` `}` `` and `the end of the file`, at the `=>`. Hint: ``a line ending in `=>` takes its statement from the next line: write it there, or on the `=>`'s line``.
- `expected a pattern: Member, Member(…) or _, found <token>`. Hint: `an arm is <pattern> => <statement>`. So is `` expected `=>` after the pattern, found <token> ``, and `` expected `=>` after the guard, found <token> `` for an arm that took a guard.
- `a condition is a bool, found <type>`, for a guard of another type, as for an `if` (§4.5). Hint: the one an `if` gives, such as `compare it: name != ""`. A guard that reads a name its pattern did not bind is `unknown name "<name>"`.
- `expected a name to bind, _ or a literal, found <token>`, inside `Ok(…)`, `Err(…)` or a member's places, as for a float, a duration or `-1`.
- `a list place is the empty list [ ]` and `a map place is the empty map { }`, for a list or map with items in a place, and `a literal place holds no #{…}`, for a string that interpolates. Hint: `bind it and test it in the arm`.
- `cannot compare <place type> with <literal type>`, as in `cannot compare str with int` for `Ok(1)` of a `result[str, str]`, as a comparison of the two reads (§6.3). Hint: `compare values of one type`. A type that does not compare is `<type> values cannot be compared`, and `nil` at a place that is never nil is `Ok's value is a str, which is never nil`. A place is named `<Member>'s value`, or `<Member>'s value <n>` for a member that carries several.
- `match does not cover Ok`, for a member whose only arms hold literal places, with the hint `add an arm for it: Ok(v) => …, or _ => … for the rest`, `Ok() => …` for a `result[nil, E]`. So it is for a member whose only arms are guarded. An arm with literals, or a guard, after the member's full arm is `Ok has two arms`.
- `Failed carries 2 values, found 1`, for a member pattern with fewer or more places than its member carries, and `Failed carries 2 values` for `Failed` alone. Hint: `write Failed(_, _)`, a `_` for each value. For a member that carries none, `Queued(x)`, it is `Queued carries no values`, hint `write Queued`. On a result it is `Ok carries 1 value, found 2`, and `Ok carries 1 value` for `Ok` alone, hint `write Ok(_)`; `Ok()` is `Ok carries 1 value, found 0`. On a `result[nil, E]`, whose `Ok` carries no value, `Ok(_)`, `Ok(v)` and `Ok(nil)` are `Ok carries no values`, hint `write Ok()`, and `Ok` alone is `Ok is written Ok() on a result that gives nothing`, hint `write Ok()`.
- A missing member that carries values is written with its places in the coverage hint: `match does not cover Failed`, hint `add an arm for it: Failed(_, _) => …, or _ => … for the rest`.
- `` `<name>` is already <what> ``, for an arm that binds a name already in scope (§4.3), and `"<name>" is already declared`, for a pattern that binds one name twice.
- `` `<name>` is not mut ``, for an arm that changes a name it binds without `mut`. Hint: `write mut before it where the arm binds it: mut <name>`.
- `` `mut` marks only a local, an arm's binding or a parameter ``, for a `mut` before `_`. Hint: `drop the mut: _ binds nothing`. Before a literal the hint is `drop the mut: a literal binds nothing`.
- Warning: `code after match never runs`, with the note `each arm of this match returns, breaks, continues or fails`.
- `expected <first>, found <later>`, at the value of a later arm of another type, as in `expected int, found str`, with the note `the first arm gives <first> (<path>:<line>)`.
- `the match is used as a value, but this arm gives nothing`, at the arm's last statement, or its empty block. Hint: `end it on the value it gives, or on return, break, continue or fail(…)`.

## 5. Declarations and constants

### 5.1 Declarations

```text
decl       = identifier '::' definition
definition = expr                                         (a constant, §5.2)
           | proc_decl                                    (§6.1)
           | struct_decl | enum_decl                      (§2.5, §2.4)
           | qualified_name body                          (a struct constant, §5.3)
           | type                                         (a type alias, §2.14)
           | 'queue' [ body ]                             (§9.1)
           | 'jail' [ body ]                              (§8.1)
           | 'agent' '(' qualified_name ')' [ body ]      (§7.1)
           | 'service' '(' qualified_name ')' [ body ]    (§10.1)
```

The top level of a file holds its imports (§12.4), then declarations and the `daemon { … }` block, in any order. Every declaration has the shape `name :: value`:

| Form | Declares | Section |
| --- | --- | --- |
| `NAME :: value` | a constant | §5.2 |
| `name :: proc(params) -> T { … }` | a proc | §6.1 |
| `name :: proc(params) -> afkd.Scope { … }` | a config's own withable: a proc that gives an `afkd.Scope`, which `with` enters | §4.12, §14.6 |
| `Name :: struct { … }`, `Name :: enum { … }` | a struct or an enum type | §2.5, §2.4 |
| `NAME :: Struct { … }` | a struct constant, written as a settings body | §5.3 |
| `Name :: type` | a type alias: a second name for the type | §2.14 |
| `name :: agent(claude) { … }` | an agent of a worker kind, declared as a block, at the top level and in a proc's block alike; a local made by a call is `name := claude.agent(…)` | §7.1 |
| `name :: jail { … }` | a jail policy | §8.1 |
| `name :: queue` or `name :: queue { … }` | a queue lane | §9.1 |
| `name :: service(kind) { … }` | a service and its trigger kind | §10.1 |

- **Immutable.** A top-level name is never assigned (§4.4).
- **Order-independent.** A declaration may use a name declared later in the file, or in another file of the package.
- **Unique per package.** A name is declared once across all the files of its package, except that each file of package main may declare a `main` proc of its own, named by its file, `main~a` (§12.1), and two names that differ only in case are an error (§1.4). The same name in two packages is two declarations, `shared.develop` and `apps.develop`.
- **The kind is fixed.** The kind before an agent's call, `claude` in `claude.agent(…)`, and in parentheses after `service` is a name written in the source, never computed: a compiled-in kind, under the name its import binds, or a plugin's.
- **Named in its case** (§1.5): `UPPER_SNAKE` constants, types and type aliases cased as a type, `lower_snake` for the rest.
- **The `daemon { … }` block** is the daemon's own settings, not a declaration: one per config, in package main (§15.1).
- **No top-level code.** Statements stand only in procs and slots (§4). A `for` at the top level is an error: there is no templated declaration, so each definition is written out, and the code they share goes in a proc they call.
- A constant, struct, enum, type alias, agent, jail or proc may also be declared inside a block of code (§5.4).
- **A declared proc may return `afkd.Scope`** as its one, whole return type, top-level or local, and is then a withable: `with` takes a call of it (§4.12). It is the only place the type may be written as a return type: `-> int, afkd.Scope`, `-> list[afkd.Scope]`, `-> afkd.Scope?` and the return type of an inline proc are errors, as is a parameter, a struct field and a type alias of it. Its body is the setup, and it gives the `afkd.Scope { cleanup: … }` of §14.6 as its value, last or by `return`. Such a proc is no value, so it is not assigned, passed, held or bound with `fn.partial`.

```afk
import "afkd"
import "ai:claude"
import "svc:daily"

REPO :: "/srv/afkd"

Verdict :: enum { Approved, Rejected }

reviewer :: agent(claude) { model "opus" }

nightly :: service(daily) {
  at       "02:30"
  work_dir REPO

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    if review(run) == Rejected { fail("the nightly diff was rejected — 却下") }
  }
}

review :: proc(run: afkd.Run) -> Verdict {
  reply := ok(
    ask reviewer("Review the diff in #{run.scratch_dir}. Answer approved or rejected."),
  ) ?? ""
  if reply == "approved" { return Approved }
  Rejected
}
```

`nightly` uses `review`, which is declared after it.

**Errors**

- `"<name>" is declared twice in package <package>`, with the note `first declared here (<file>:<line>)`. Hint: `rename one of them, or delete one`.
- `"<name>" and "<name>" differ only in case` (§1.4).
- ``a `for` runs only inside a proc or a slot``. Hint: `write each definition out, and put the part they repeat in a proc they call`.
- `` expected `::` after `<name>`, found `:=` `` (§1.6).
- `` expected `(` and the service kind, as in `service(interval)`, found `{` ``, for a service with no kind.
- `` `<name>` is already the package <path> `` or `` `<name>` is already the plugin <install> ``, for a top-level name equal to a name its file imports, and `` `<name>` is already a top-level name of package <package> `` at an import of a name another file of the package declares (§12.6).

### 5.2 Constants

```text
constant = identifier '::' expr
```

A constant names a value that is known at load.

- **Load-time values only.** The value is an expression of literals, other constants of any package, `env.get(…)`, operators, interpolation, and list, map and struct literals. A named proc is a value too (§6.4), and so is a struct written as a settings body, `DEV_TEAM :: Team { key "DEV" }`, which is the value its literal makes (§5.3). Four kinds of call make a constant: `env.get(…)`, which reads the variable as the constant is evaluated; a call of a top-level proc, which runs at load (**Calls at load**, below); a std function that runs at load, such as `len` or `str.lower(…)` (§14 marks each one); and an `fn.partial` of load-time values (§6.6). An agent is no call: `reviewer :: agent(claude) { … }` is a block whose settings are load-time values in turn (§7.1). A proc and a std function that runs at load are called only in a constant's own value, top-level or local, in a setting (§5.3) and in a parameter's default (§6.2).
- **Typed by its value.** A constant is never annotated (§2.11). `GH_TOKEN :: env.get("GH_TOKEN")` is a `str?`, and `HOOK :: env.get("HOOK_API") ?? "dev-hook"` a `str`.
- **A fallback that fails the load.** A `fail(…)` may stand as the right side of a `??` anywhere in the value: `GH_TOKEN :: env.get("GH_TOKEN") ?? fail("GH_TOKEN is unset")` is a `str`. It runs only when the left side is `nil`, as an `ok(…)` of a result's `Err` is, and then fails the load at the `fail` with its message, as a `fail` a proc reaches at load fails it at the call. Its reason is evaluated with the rest of the value, so a name in it is checked whether or not it runs. Both sides of every other `??` in the value are evaluated too, so a fallback inside another `??`'s right side runs whenever its own left side is `nil`: chain the reads instead, `env.get("A") ?? env.get("B") ?? fail("A and B are unset")`. This is how a config requires a variable it has nothing to fall back on, such as a secret. Any other `fail(…)` in a constant is refused, since the value is evaluated whole and it would always fail the load.
- **No run data.** No run exists at load, so a constant never reads `run`. Code gets the run from its slot's parameter (§10.3).
- **No cycles.** A constant that depends on itself, directly, through other constants or through a proc it calls, is an error that names the chain, each proc on it too. A proc's reads count whatever branch would run.
- **Immutable, all of it.** `REPO = …`, `SITES["blog"] = …` and `CHECKS = [ … ]` are errors (§4.4). Copy a constant into a local to change the copy.
- **Faults are load errors.** A division by zero, an overflow, a literal index off a constant list the list lacks and a missing key of a literal key path (§3.6) fail the load where code would fail the run. A list read at an index that is not there is not a fault but `nil`, as a missing map key is, unless the index is a literal off a constant.
- **Descriptions.** `///` lines directly above a constant, top-level or local, are its description (§1.2).

**Calls at load.** A top-level constant's value may call a top-level proc, `repo_dirs()` or `shared.repo_dirs()`, or a std function that runs at load, `str.lower(…)`, its arguments load-time values. The proc runs as the constant is evaluated, at each load and again at each reload, on the machine that loads the config, and what it returns is the constant's value, typed as the proc's return type. A local constant (§5.4), a setting (§5.3) and a parameter's default (§6.2) call a proc the same way, under the same rules, and what the proc returns is their value, checked against the type the place takes.

- **It only computes.** The proc, and every proc it calls, may use locals, `if`, `match`, `for`, operators, interpolation, its parameters, constants, named procs, `Ok(…)` and `Err(…)`, `fail(…)`, and the std functions that run at load (§14), `env.get(…)`, `os.platform()` and `os.hostname()` among them, the `time` calculators (§14.8), and the `list` functions that take a proc, `list.map` among them, whose procs are written in the call: by name, as an `fn.partial` of one or as an `fn.compose` of those (§14.24, §14.21). `env.get` reads the environment of the process that loads, and `os.hostname()` that machine's name; the `time` calculators read the zone of the process that loads, as a run's do.
- **Anything else is refused**, whatever branch would run: a `$` line, `with`, `parallel`, `sh`, `exec`, `list.push` and `map.delete`, every other std function, `time.now()`, `path.abs(…)` and `fs.read_file(…)` among them, a plugin action, an agent or any other definition, a call through a proc value or a slot, a proc held in a constant, a local or a parameter that is passed to one of the `list` functions that take a proc, and a local definition in its body, whose names are not bound yet at load. The error is at the call and names the first such thing, where it is, and the procs it is reached through.
- **A std function at load** computes as in a run, from the same arguments, to the same value. One that can fail returns its result, which `match` reads and `ok(…) ??` takes a fallback over, and a fault fails the load as `fail` does. An empty list's `math.sum` is `0` or `0.0` by the item type its list is written with, as in a run: a parameter's or a local's type, `xs: list[float] = [ ]`, or the return type of the proc whose call gives the list, followed through untyped locals, constants and type aliases. An empty list written with no type, such as a `for` variable's, is refused.
- **Code's rules hold inside it.** `??` runs its right side only on `nil`, which an `ok(…)` of an `Err(…)` is, `&&` and `||` stop early, and a missing map key and a list index that is not there read `nil`.
- **It can fail the load.** A `fail(…)` it reaches is a load error at the call, carrying its message, and so is a fault it runs into, such as a division by zero or a write to an index out of range.
- **It is bounded.** What a proc builds is held to the limits on a constant's value, and the procs a load calls run at most 1,000,000 steps in all. Their calls, statements and expressions nest at most 256 deep, and a proc that calls itself at load, as `fact` does for `FACTORIAL :: fact(5)`, runs under that bound (§6.3).
- **Where a call runs.** A top-level or local constant, a struct constant's body, a setting of a queue, a jail, a service or the `daemon` block, and a parameter's default call at load; a field default and an agent's setting or argument call no proc. The proc called is a top-level one: a local proc is not bound yet at load. A `fail(…)` fallback fails the load in a constant, in a setting and in the arguments of a call either makes; a field default, an agent's setting or argument and a parameter's default take none, since a default stands in only for an argument a call leaves out.

The limits on a constant's value:

| Limit | Bound | What counts |
| --- | --- | --- |
| Nesting | 256 deep | lists, maps and structs inside one another, the innermost value a level, so `[ [ 1 ] ]` is 3 deep; the type the value is inferred counts too |
| Values | 100,000 per constant | each scalar, `nil` and proc counts one, and each list, map and struct one beside what it holds, so `[ 1, 2 ]` is 3 |
| Text | 4 MiB per constant | the UTF-8 bytes of every string the value owns, its map keys and its struct and field names included |
| Reads | 400,000 values and 16 MiB of text per load | every read of a constant counts the constant whole, before it is copied: a constant's value reading another, and each read in code or in a setting |
| Steps | 1,000,000 per load | each statement, expression and loop step of the procs a load calls is a step, and each value they read, bind, assign, pass or return a step more for each value it holds and for each 64 bytes of its text |

Each constant a value reads counts whole, however little of it the value keeps: `[ BIG[0], BIG[0] ]` counts `BIG` twice. A constant past a bound has no value, so a chain of constants that each read the next is one error where it crosses the bound, and every read after the load's bound fails without another message.

<!-- validate: decl -->
```afk
REPO      :: "/srv/afkd"
TRIES     :: 3
PARK_AT   :: 0.92
POLL      :: 1h30m
GH_TOKEN  :: env.get("GH_TOKEN")
HOOK      :: env.get("HOOK_API") ?? "dev-hook"
DOCS      :: "#{REPO}/docs"
CHECKS    :: ["cargo fmt --check", "cargo clippy -- -D warnings"]
ALL_TRIES :: TRIES * 2
SITES :: {
  blog: { dir: "/srv/blog", host: "blog.example.com" },
  "web-ui": { dir: "/srv/web ui", host: "ウェブ.example.com" },
}
BLOG     :: SITES["blog"] ?? { dir: "/srv", host: "localhost" }
BLOG_DIR :: BLOG["dir"] ?? "/srv"
HAS_BLOG :: SITES |> map.has_key("blog") && len(SITES) > 1
```

The dirs a jail binds on this machine, worked out at load:

<!-- validate: decl -->
```afk
import "std:env"
import "std:os"

HOME :: env.get("HOME") ?? "/root"

/// The repo and its cache, where this machine keeps them.
///
/// Returns the repo's dir and its cache dir.
repo_dirs :: proc() -> list[str] {
  mut root := env.get("REPO_DIR") ?? "#{HOME}/src/app"
  if os.hostname() == "build-01" {
    root = "/srv/app"
  }
  [root, "#{root}/.cache"]
}

DIRS :: repo_dirs()

repo_jail :: jail {
  network    "localhost:*"
  read_write DIRS
  read_only  "/usr/", "/etc/ssl/"
}
```

**Errors**

- `a constant must be known at load: <what> is not`, at the part of the value that is not: `a call is not`, for an agent call, a member build such as `Ok(3)`, a local proc, a call through a proc value and a `fail(…)` anywhere but the right side of `??`, `prelude function "sh" is not`, `fs.read_file is not`, `agent "builder" is not`, and ``an `if` is not``, ``a `match` is not`` and ``a `with` is not`` for those values (§4.5). Hint: `a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals, and calls of top-level procs and of the std functions that run at load`. For that `fail(…)` the hint is `in a constant's value, fail(…) runs only as the right side of ??, when the left side is nil: env.get("TOKEN") ?? fail("TOKEN is unset")`. In a field default or an agent's setting or argument, which call nothing but `env.get(…)`, the hint stops at `struct literals`, a `fail(…)` fallback's included.
- `"A" could be the constant A or the member Grade.A`, at a word a load reads that names a value, a constant or a proc, and is also spelled as a member of an enum the file sees (§2.4): a load guesses neither. `A` is both an `UPPER_SNAKE` constant's spelling and an `Ada_Case` member's. Hint: `write Grade.A for the member, or rename the constant`. A word that names nothing, or only a type, is the member's word, and the checker judges its place.
- `failed at load: GH_TOKEN is unset`, at the `fail(…)` on the right of `??` that ran, in a constant, a setting or a plugin config file (§13.9), with its message, `failed` for a bare `fail()`. Hint: `the fail(…) after ?? runs when the left side is nil at load; set what the left side reads, or give ?? a value to fall back on`.
- `constant cycle: ROOT -> HOME -> ROOT`, at the first constant of the chain. Hint: `a constant cannot depend on itself`. A proc a read goes through is named between the constants: `constant cycle: ROOTS -> repo_dirs -> ROOTS`.
- `repo_dirs() cannot run at load: it reaches sh at daemon.afk:12, through repo_dirs -> probe`, at the call, for what a proc reaches that does not only compute. The chain is left out when the called proc holds it itself. Hint: `a proc called at load computes from its arguments, constants and the std functions that run at load; run sh in a slot`, naming what it reaches, or, for a local definition, `a proc called at load declares no local definitions: move WIDTH to the top level`.
- `repo_dirs() failed at load: REPO_DIR is unset`, at the call, with the message of the `fail(…)` it reached, `failed` for a bare `fail()`, or the fault's own, such as `division by zero` or, for a write, `index 5 is out of range for a list of 3 items`, or a std function's fault, such as `math.min: the list is empty`. Hint: `a call at load fails the load where it would fail a run; set what it reads where the config loads, give what it reads a fallback, or call it in a slot`.
- `total() cannot run at load: math.sum of an empty list is 0 or 0.0 by the list's item type, which is not known at load`, at the call, for a `math.sum` of an empty list that no written type gives an item type, in the proc or called directly. Hint: `write the list's type where it is bound, as in xs: list[float] = [ ], or call it in a slot`.
- `read_rows[Row]() cannot run at load: json.decode in read_rows reads its type parameter T, whose type is not known at load`, at the call, for a proc with type parameters whose `json.decode` reads a type that names one of them, in its brackets, `json.decode[list[T]](text)`, or in the typed local it goes to, `rows: list[T] = ok(json.decode(text)) ?? [ ]`, however deep in the type the parameter is (§14.10). Hint: `a call at load decodes a type written out in full; decode it in a slot, or write its type without T`, naming the parameter.
- `time.now() cannot run at load`, at the call, for a std function that does not run at load, called directly in a constant, a setting or a default. Its arguments are not read. Hint: `a call at load runs the std functions that compute from their arguments, and env.get, os.platform and os.hostname; call time.now in a slot`.
- `repo_dirs() ran past the load's 1000000 steps`, at the call that crosses the bound; every call after it fails without another message. Hint: `the procs a load calls run at most 1000000 steps in all; compute less at load, or call it in a slot`.
- `repo_dirs() nests deeper than 256 at load`. Hint: `a proc called at load, with the procs it calls, nests calls, statements and expressions at most 256 deep`.
- `unknown name "run"`, for run data in a constant or a setting. Hint: `settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR`.
- `cannot assign to constant "<name>"` (§4.4).
- `nesting deeper than 256`, at the constant's name, or at the call for a value a proc builds at load. Hint: `lists, maps and structs nest at most 256 deep in a constant's value and in its type`.
- `value larger than 100000 values` and `value larger than 4 MiB of text`, at the constant's name, or at the call for a value a proc builds at load. Hint: `a constant's value holds at most 100000 values and 4 MiB of text, and each constant it reads counts whole`.
- `constants read more than 400000 values in all` and `constants read more than 16 MiB of text in all`. Hint: `the constants of a load read at most 400000 values and 16 MiB of text in all, and each read counts the constant it reads whole`.
- `division by zero`, `integer overflow`, `float overflow` and `duration overflow` (§3.2), `index 5 is out of range for a list of 3 items`, for a literal index off a constant list, and `constant map ROOTS has no key "blgo"` (§3.6), each at the value.

### 5.3 Settings bodies

```text
body       = '{' { setting } '}'
setting    = identifier ( expr [ '~' expr ]               (a value, or a jitter range, §1.7)
                        | expr ',' expr { ',' expr }      (a list without brackets)
                        | slot )                          (§10.3; a slot also takes a proc's name, an expr)
slot       = 'proc' '(' [ slot_param { ',' slot_param } [ ',' ] ] ')' block
slot_param = name ':' type
```

The bodies of a queue, a jail, a service, an agent and a struct constant are settings bodies: each line is a key and its value. A body is declarative, never code; its slots hold code (§10.3). A local agent, made by a call as the value of a `:=` local, takes its settings as the call's arguments instead (§7.2).

- **One per line.** A setting is `key value`, one per line, or separated by `;` (§1.3).
- **Typed keys.** Every key has a type its body's schema gives it: §8.1's for a jail, §9.1's for a queue, §10.2's and the trigger kind's for a service, and the struct's fields for a struct constant.
- **Values.** A value is read at load, as a constant is: a literal, a constant, `env.get(…)` with a `??` fallback where the key takes a `str`, a `??` whose right side is `fail(…)`, which fails the load when the left side is `nil` (§5.2), an interpolated string, a list or map literal, an enum's member in full, `Stage.Canary`, or as its bare word where the key takes one (below), the name of a definition where the key takes one, such as `jail repo_jail`, or a call of a top-level proc or of a std function that runs at load, which runs at load as a constant's does (§5.2), its value checked as the key's type and rules check any value.
- **Words.** A key that takes one of afkd's or a plugin's words takes it bare, `keep_runs On_Fail`, and only so. A key's type is always known, so one spelling is enough. A key or field of a declared enum, a config's own, a plugin's or a std one, as `day` takes `time.Weekday`'s, takes its member as the bare word, `stage Canary`, and any other value of the enum code writes: the member in full, `Stage.Canary`, a constant that holds one, or a call at load that returns one. Each loads to what the bare word does. A bare word is always the enum's member, whatever else is in scope by that name: with `mon :: queue { … }` declared, `day Mon` is `time.Weekday.Mon`. A quoted word is an error, and `afk fmt` keeps a member as it is written. An enum with a member that carries values is set as code writes it, `stage Running(2)` or `state Queued`, the bare member with its values (§2.4).
- **Lists without brackets.** A key typed as a `list` takes its items with commas between them: `read_only "/usr", "/etc/ssl"`, `day Mon, Wed, Fri`, `events Create, Modify`.
  - One item is a list of one: `match "**/*.md"`.
  - A value that is already a list is that list, not a list of lists: `paths DOC_PATHS`, with `DOC_PATHS :: ["docs", "README.md"]`.
  - A line that ends in `,` carries the list onto the next line (§1.3), so a long list is one item per line.
  - The empty list keeps its brackets: `ignore []`.
  - Brackets stay legal, and `afk fmt` drops them, writing one item per line under the first when the list does not fit on one.
  - Only a setting drops them. In code and in a constant, a list literal keeps its brackets.
- **Maps.** A key whose value is a map takes a map literal, `env { GH_TOKEN: TOKEN }`, whose braces are the map's and whose entries need commas. An entry's value is any value the map's item type takes, as a bare word, `{ web: canary }`, the member in full or a constant.
- **Slots.** A key that the schema makes a code slot takes a proc, `proc`, a parameter list and a block: `on_start proc() { … }`, `on_run proc(run) { … }`. Or it takes the name of a proc of its type: `on_run build` (§10.3).
- **Each key once.** An unknown key, and a key written twice, are errors. A required key left out is an error at the definition's name.
- **A struct constant's body.** At the top level, `NAME :: Header { key value … }` is a constant of a struct (§2.5) when the header names one: a struct of this package or an imported one, `flow_linear.Team`, itself or through a type alias that takes no type parameters, `IntBox :: Box[int]`, whose types the alias gives in full. Its keys are the struct's fields, typed as the struct writes them, a generic struct's with the types the alias gives put in. Each takes the value its type takes in a body: an enum member bare, a lone item as a list of one, `{ }` as an empty map, and any value a literal takes at the top level, under a top-level constant's load rules (§5.2), so `fn.partial(…)` and a call of a top-level proc run at load and a nested struct literal is built. A proc field takes `on_done proc() { … }`, written in place, or any value of its proc type, a proc's name, an `fn.partial(…)` or a constant, as a literal's field does. A defaulted field and a `T?` field may be left out, holding their default and `nil`; every other field is required, a proc field with neither default nor `?` included, and is `missing required setting` where it is left out. The constant is the value the literal of the same fields builds, so `NAME` and `pkg.NAME` read, compare and pass as that struct, and its name is `UPPER_SNAKE`. A struct or an alias that takes type parameters is refused as a header, since a body cannot give its types: write the literal, `NAME :: Box[int]{ value: 7 }`. A plugin's struct is no header either, since a config declares no fields for it. `afk lint` asks for this form where a top-level constant is written as a literal of a struct a body may name, the `struct-constant-body` rule (§16.4), and `afk fmt` writes it, each `field: value` a `field value` setting, where the declarations of the tree it formats say a body may name the header, as a load reads it; a literal whose struct they do not place stays as written, and a file read alone, as standard input is, places only the structs it declares. A constant of a `_test.afk` file (§19.2), which may hold no settings body, is neither reported nor rewritten.
- `afk fmt` lines up the values of consecutive one-line settings, and sets each slot apart with a blank line.

```afk
import "std:env"
import "std:int"
import "svc:fswatch"

TOKEN     :: env.get("GH_TOKEN") ?? fail("GH_TOKEN is unset")
DOC_PATHS :: ["docs", "README.md"]
SITES     :: { blog: "/srv/blog", "web-ui": "/srv/web ui" }

docs :: service(fswatch) {
  paths    DOC_PATHS
  events   Create, Modify
  match    "**/*.md"
  ignore   "**/node_modules/**", "**/下書き/**", "*.tmp"
  debounce 2s

  work_dir    SITES["blog"] ?? "/srv"
  autostart   false
  description "Rebuilds #{SITES["web-ui"] ?? "the site"} when the docs change — ドキュメント"
  env         { GH_TOKEN: TOKEN, LOG_LEVEL: "info" }

  on_run proc(_run, changes) {
    $ ./build-docs.sh #{int.to_str(len(changes))}
  }
}
```

A word is written bare, and a struct's enum field takes a member in full or a constant of it too, each loading to what the bare word does:

```afk
import "std:int"
import "std:str"
import "svc:fswatch"

Stage :: enum { Canary, Stable }

Target :: struct { stage: Stage, order: list[Stage] }

LIVE :: Stage.Canary

STAGING :: Target {
  stage Canary
  order Stage.Stable, LIVE
}

heavy :: queue { capacity 2 }

docs :: service(fswatch) {
  paths     "docs"
  events    Create, Modify
  queue     heavy(priority=High)
  keep_runs Always

  on_run proc(_run, changes) {
    $ ./build-docs.sh #{int.to_str(len(changes))} #{str.from_enum(STAGING.stage)}
  }
}
```

A setting that calls a proc, so the jail binds the dirs this machine keeps the repo in:

<!-- validate: decl -->
```afk
import "std:env"
import "std:os"

HOME :: env.get("HOME") ?? "/root"

/// The repo and its cache, where this machine keeps them.
///
/// Returns the repo's dir and its cache dir.
repo_dirs :: proc() -> list[str] {
  mut root := env.get("REPO_DIR") ?? "#{HOME}/src/app"
  if os.hostname() == "build-01" {
    root = "/srv/app"
  }
  [root, "#{root}/.cache"]
}

repo_jail :: jail {
  network    "localhost:*"
  read_write repo_dirs()
  read_only  "/usr/", "/etc/ssl/"
}
```

**Errors**

- `unknown setting "<key>" for <body>`, where `<body>` names the body as `service(daily)`, `queue`, `jail` or `Target`, the struct a body fills in. Hint: `did you mean "day"?`, or `its settings are capacity` when nothing is near.
- `"Stage" is an enum, not a struct`, for a header that names an enum. Hint: `an enum's value is a member: NAME :: Stage.Canary`.
- `"Id" is a type alias, not a struct`, for an alias of no struct, and `"afkd.Run" is not a struct`, for another type, a plugin's struct among them. Hint: `a settings body fills in a struct, declared with Name :: struct { field: type, … }`. The one error is the header's: its name is not judged.
- `setting "<key>" is set twice`, with the note `the first is here (<file>:<line>)`. Hint: `remove one of them`.
- `missing required setting "<key>" for <body>`, at the definition's name. Hint: `add at "…"`, `add every 5m`, or for a slot `add on_run proc(run) { … }`.
- `expected <type>, found <type>`, with the note `setting "capacity" takes an int`. Hint: `write 4 without quotes`, or the fix for the value written. A constant of the wrong type gets a second note at the constant: `"PORT" is an int, declared here (daemon.afk:2)`. A value of another type where a declared enum's member goes is the same error, `expected Stage, found Rollout`, with the note `setting "stage" takes a Stage` and, where the two types call for no other hint, the hint `write one of Canary or Stable`.
- `<key> has no value "<word>"`, with the note `keep_runs takes Always or On_Fail`. Hint: `did you mean "Always"?`, or `write one of its words, such as keep_runs Always`.
- `<key> takes a bare word`, for a value of a key of afkd's or a plugin's words that is no word: no type names those words, so no constant or call holds one. Hint: `write one of always or on_fail`.
- `<word> is a bare word here`, for a quoted word. Hint: `write always, without quotes`.
- `unknown name "<word>"`, for a bare word that names nothing. Hint: `a string is quoted: "opus"` where the key takes a string, `did you mean "true"?` for a bool, `did you mean "heavy" (daemon.afk:2)?` for a name near one in scope, and `declare it: lane :: queue { … }` or `declare it: work_jail :: jail { … }` where the key takes a definition.
- `<key> must be <min> to <max>, not <n>`, as in `capacity must be 0 to 32, not 33`, or `<key> must be at least 1, not 0` for a key with no upper bound.
- `<key> takes an absolute path, not "<path>"`. Hint: `start it with /; a relative path, "." included, is an error here`.
- `"<name>" is not an environment variable name`, for a map key of a service's `env`, with the note `a name is letters, digits and _, not starting with a digit`. Hint: `write GH_TOKEN`. For an entry of a jail's `env` the hint quotes it, `write "GH_TOKEN"` (§8.1).
- `<key> takes no jitter range`. Hint: `write one duration`. The range's own errors are §1.7's.
- `<key> takes a value, not a { … } block`. Hint: `write autostart true`.
- `"<key>" is not a code slot: only a slot takes a proc`. Hint: `drop the proc and its parameters: env …`.
- `` the list after `<key>` ends in `,`, but no item follows `` (§1.3).
- `` setting `<key>` has no value ``. Hint: ``write `<key> value` or `<key> { ... }` ``.
- `a jitter range is written lo~hi, not lo to hi` (§1.7).
- The slot errors are §10.3's.
- `near() cannot run at load: a proc called at load is a top-level one, and near is local`, at the call, for a local definition's setting that calls a local proc, directly, inside another call or in a string. Hint: `move near to the top level of the file`.
- `jail cycle: repo_jail -> repo_dirs -> repo_jail`, at the call, for a setting whose proc reads back the definition the setting is of, naming each proc the read goes through; `service cycle: …` and `queue cycle: …` for the others. Hint: `a jail cannot depend on itself`. A call's other errors are §5.2's, each at the call: what the proc reaches that does not only compute, a `fail(…)` or fault it runs into, the load's steps, and how deep it nests.
- `failed at load: GH_TOKEN is unset`, at a `fail(…)` on the right of `??` that ran, in the value or in the arguments of a call it makes (§5.2). A setting's own is reported once the load has no other error.

### 5.4 Local definitions

A constant, struct, enum, type alias, agent, jail or proc may be declared inside any block of a proc or a slot, with the same `name :: value` it takes at the top level. An agent there is its block, `critic :: agent(claude) { … }`, as at the top level; `::` declares an agent only as a block, and the call that makes one, `critic :: claude.agent(…)`, is an error (§7.1). It belongs to that block. An agent made with `:=` instead is a local, made by the call alone, whose arguments are read when its code runs (§7.1).

- **What stays top level.** A service, a queue and the `daemon` block are declared at the top level only: the daemon finds services, queues and its block there.
- **Checked as top-level ones are.** A local definition is checked at load. Its value, settings, an agent's settings, field types and parameter defaults read load-time values only: literals, constants, `env.get(…)` and the definitions in scope, though a parameter default names no agent or jail (§6.2). A constant's value, a setting and a parameter default may call a top-level proc or a std function that runs at load, which runs at load (§5.2). A local, parameter or loop variable of the code around it is never one, since no run exists at load. Its name is in its case (§1.5).
- **Scope.** A local definition is visible in its whole block, before its declaration too, as top-level names are in a package, and in nested blocks and local procs. It is visible nowhere else: not to callers, other procs or slots, other files or packages, the CLI or the dashboard.
- **No shadowing.** A local definition whose name is already in scope is an error: a local, parameter, loop variable, enclosing local definition, type parameter of the proc around it, top-level name of the package, name the file imports or prelude function, as every name a program declares is (§12.6). So is a local declared later in the block with its name, and so are two of one name in a block. The rule holds inside a local proc too: its parameters and locals take no name of the code around it, though it cannot read those names, as the local definition sets them aside (§4.4).
- **Local procs are bound at load with `::`.** A local proc, declared `name :: proc(…) { … }`, is bound at load as a top-level one is, when no local or parameter exists. It sees the constants and definitions in scope, never the locals or parameters of the code around it. It is a plain proc, and a value of it carries no state (§6.4). A proc that reads those is written inline, `name := proc(…) { … }`, a value made when the code runs, which copies in what it reads (§6.4).
- **Descriptions.** `///` lines directly above a local definition of any kind are its description, as above a top-level one (§1.2). The parser reads them on a service or queue too, though §5.4 refuses those declared here.
- **Identity.** A local agent, jail or proc is loaded under the hidden identity `<owner>::<name>`, named by the owner whose code holds it and by no number. The owner is the top-level proc: `review::critic`, and `review::helper::critic` for one inside a local proc; the service's slot: `ship::on_run::critic`, `selfdev.develop::on_run::scout`; or a file's `main` (§3.7), which is named by its file's stem, `main~a`: `main~a::critic`. Every char of the stem other than a letter, a digit, `_` or `-` is written as `~` and two uppercase hex digits per UTF-8 byte, so `deploy.v2.afk` is `main~deploy~2Ev2`, and `a.b.afk` and `a~b.afk` (`main~a~2Eb`, `main~a~7Eb`) stay two names. The identity is what a worker's task and a local agent's conversations (§7.5) carry, and what a run's tree shows for the agent (§17.7), where a file's `main` is shown as `main`, as in `main::critic`. An agent a local's call makes (§7.1) takes the identity a local definition of its name would. Two locals of one name in one slot or one proc, in sibling blocks or the arms of an `if`, are an error that cites the first's line, so reordering blocks, adding one above another or loading files in another order renames nothing, and the conversations carry on. The same name in two slots, or in a proc and in a local proc it holds, is two identities. A proc written inline (§6.4) is no owner: a local inside it is named by the owner or slot around it, so a `critic :: agent(claude)` in a `proc() { … }` written in `on_run` is `ship::on_run::critic`, with no line or number, and the same name there and in the rest of the slot or proc is the same error. The inline proc itself has no name: it is loaded under `<holder>::proc@<line>`, where the holder is the identity of the proc whose code writes it, or `<service>::<slot>` for a service's slot, and the line is where `proc` stands: `review::proc@12`, `selfdev.develop::on_run::proc@30`. A second on one line gets `#2`. A run's tree shows it as the holder's last name and the line (§17.7).

```afk
import "afkd"
import "ai:claude"
import "std:int"
import "svc:manual"

ship :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    diff := $ git diff origin/master
    text := match diff {
      Ok(d) => d.stdout
      Err(e) => fail("git diff: #{e.message}")
    }
    if !review(run, text) { fail("the diff was not approved") }
  }
}

review :: proc(run: afkd.Run, diff: str) -> bool {
  critic :: agent(claude) {
    model  "opus"
    effort High
  }
  MAX_TRIES :: 3
  Verdict :: enum { Yes, No }

  consult :: proc(question: str) -> Verdict {
    reply := ok(ask critic(question)) ?? ""
    if reply == "yes" { return Yes }
    No
  }

  for _ in 0..<MAX_TRIES {
    if consult("Is this diff safe to ship? Answer yes or no.\n#{diff}") == Yes { return true }
  }
  $ echo "not approved after #{int.to_str(MAX_TRIES)} tries — #{run.id}"
  false
}
```

**Errors**

- `a service is declared at the top level, not inside a proc or slot`, and `a queue is declared …`. Hint: `move "nightly" to the top level of the file: the daemon finds services, queues and the daemon block only there`.
- `the daemon block is declared at the top level, not inside a proc or slot`. Hint: `move it to the top level of a file of package main: the daemon finds its block only there`.
- `parameter "<name>" cannot be read in a local definition`, and `local "<name>"` or `loop variable "<name>"`, with the note `"GREETING" is evaluated at load, before any run, as a top-level definition is`. Hint: `use a literal, a constant or env.get(…)`.
- `helper is bound at load with ::, so it cannot read the parameter diff`, and `the local <name>` or `the loop variable <name>`, at the read, for a local proc that reads one. Hint: `make it a value made when the code runs: helper := proc(…) { … }`.
- `` `<name>` is already <what> ``, with a note at what holds the name, such as `declared here (daemon.afk:1)` for `` `path` is already a parameter `` or `imported here (…)` for `` `fs` is already the package std:fs ``, and none for a prelude function. Hint: `give it another name`. A local declared later with the name of a local definition of its block gets §4.3's error, `` `early` is already a local definition ``, and a local definition named after a type parameter of the proc around it gets `` `T` is already a type parameter of first ``, with the note at the parameter (§6.7).
- `"<name>" is declared twice in this block`, with a note at the first. Hint: `rename one of them, or delete one`.
- `"<name>" is declared twice in <owner>`, such as `"critic" is declared twice in ship::on_run`, at the second of two local definitions or made agents of one name in one slot or proc, in sibling blocks or the arms of an `if`, with the note `first declared here (daemon.afk:12)`. A file's `main` is named `main` there, and a local proc of it `main::helper`, never its hidden `main~<escaped stem>`. Hint: `rename one of them, or delete one`.
- `unknown name "<name>"`, for a local definition used outside its block (§1.4).

## 6. Procs

### 6.1 Declaring a proc

```text
proc_decl = identifier '::' 'proc' '(' [ params ] ')' [ '->' returns ] block
params    = param { ',' param } [ ',' ]
param     = 'mut' identifier ':' type
          | [ '~' ] identifier ( ':' type [ '=' expr ] | ':=' expr )
returns   = '!' | type { ',' type }
```

A proc is a named, typed sequence of statements that code calls: the language's function.

- `name :: proc(params) -> T { body }` returns one value, and `-> A, B` several (§4.8): the return types are a bare, comma-separated list that runs to the `{`, and a proc type alias's runs to the end of its line (§2.14). A proc that returns nothing leaves `-> T` out. A type in parentheses is the type itself, so `-> (T)` is `-> T`, and `afk fmt` writes it so; parentheses hold one type, and `-> (A, B)` is an error. Each type takes its own `?`: `-> int, list[str]?` makes only the second optional.
- **A proc type among the return types** returns one type (§2.7): in `-> proc() -> int, str` the proc returns two values, a `proc() -> int` and a `str`. A proc type of several values is named with an alias, as `Pair_Source` below is. A proc that returns more than two values is the `too-many-returns` warning (§16.4).
- `!` stands alone after the `->`: `-> int, !` and `-> !, int` are the error below.
- A proc that declares `-> T` returns its body's last expression, and leaves early with `return value`. Every path ends on its value, a `return` or a statement that is a call typed `!` (§4.8).
- A proc that never returns declares `-> !`. Every path through its body ends in a statement that is a call typed `!`: a `fail(…)`, a call of another `-> !` proc by its name or through a proc value, or an `if … else`, a `match` or a `with` each of whose blocks ends so. A path that can reach the end of its body is an error at the body's end, and a `return`, bare or with a value, is an error on its line. A call of it is typed `!`, as `fail(…)` is (§4.9). `!` is written only alone after the `->` of a proc or a proc type (§2.7), and is an error anywhere else a type is written.
- A proc's name is `lower_snake` (§1.5). It is declared at the top level of a package, or in a block of code as a local definition (§5.4).
- A parameter list over several lines follows the comma rules of lists (§1.7). `afk fmt` breaks one that does not fit on a line into one parameter per line.

<!-- validate: decl -->
```afk
Verdict :: enum { Blocked, Approved, Rejected }

prompt :: proc(name: str) -> str {
  match fs.read_file("prompts/#{name}") {
    Ok(text) => text
    Err(err) => fail("cannot read #{err.path}: #{err.message}")
  }
}

gate :: proc(run: afkd.Run, phase: str) -> Verdict {
  for _ in 0..<3 {
    match ask builder(prompt("#{phase}-build.md")) {
      Ok(_) => {}
      Err(e) => fail("builder: #{e.message}")
    }
    if fs.is_file("#{run.scratch_dir}/#{phase}.blocked") { return Blocked }
    if fs.is_file("#{run.scratch_dir}/#{phase}.ok") { return Approved }
  }
  Rejected
}

split :: proc(line: str) -> str, str {
  return line, "日本 ✓"
}

log :: proc(text: str) {
  $ echo #{text}
}

stop :: proc(why: str) -> ! {
  $ echo "stopping: #{why}"
  fail(why)
}

die :: proc(msg: str) -> ! {
  stop("died: #{msg} — 日本 ✓")
}
```

A proc that returns several values writes them bare. A proc type alias names a proc type of several values, and a return list names it as one of its types:

<!-- validate: decl -->
```afk
Pair_Source :: proc() -> int, str

current_pair :: proc() -> int, str {
  return 1, "日本 ✓"
}

convert_all_webms_to_mp4 :: proc(root: str) -> list[str], Pair_Source {
  return [root], current_pair
}
```

**Errors**

- `` expected `(` and the parameters, found `<token>` ``, for `proc` with no parameter list.
- `` expected a return type, found `)` ``, for `-> ()`. Hint: ``name the types it returns, or drop `-> ()` to return nothing``.
- `` expected `)`, found `,` ``, for `-> (A, B)`: parentheses hold one type (§2.7).
- `proc "<name>" can reach its end without returning <type>`, and the other `return` errors (§4.8).
- `proc "<name>" returns !, but can reach its end`, at the body's end. Hint: `end every path with fail(…) or a call to a proc that returns !`.
- `proc "<name>" returns !, so it never returns`, at a `return` in it. Hint: `end this path with fail(…) or a call to a proc that returns !, not return`.
- `` `!` is written only after the `->` of a proc or a proc type ``, for `!` anywhere else a type is written: `x: ! = fail()`, `list[!]`, `-> int, !`, `-> !, int`, a slot type's `-> !`. Hint: `a proc that never returns is declared -> !, as in die :: proc(msg: str) -> ! { … }`.
- `` `!` is never optional ``, for `-> !?`. Hint: `drop the ?`, and for a proc type, `or write (proc(…) -> !)? for a proc value that may be nil`.
- `` `fn` is not a keyword `` (§1.6).

### 6.2 Parameters

- **Three spellings.** A parameter is `name: T`, `name := default`, whose type is the default's, or `name: T = default`.
- **Positional.** Parameters are passed by position, and a call may pass a defaulted one by position too.
- **Defaults last.** Among the positional parameters, those with a default come after those without.
- **Named-only.** A `~` before the name, `~pause := 5s`, makes a parameter named-only: a call passes it as `pause=1s`, without the `~`, never by position (§3.7). Named-only parameters come after every positional one, and may be required, with no default: `~into: str`.
- **The proc's type** writes each parameter as the proc declares it, a default as `= _` (§2.7): `retry` below is a `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`.
- **Load-time defaults.** A default is a load-time value, as a constant's is (§5.2): a literal, a constant, `env.get(…)`, a named proc (§6.4), a struct constant (§5.3), an `fn.partial` of these (§6.6), or a call of a top-level proc or of a std function that runs at load, which runs at load (§5.2), never another call, a local or a definition such as an agent, a jail, a service or a queue. It is evaluated at load, and again at each reload, so a proc's call gives what it gave on the machine that loaded the config, and what it gives is checked against the parameter's type.
- **Annotate what the default does not show.** An enum default, an empty list or map, a `nil` and an int where a float goes are written with their type: `target: Target = Staging`, `hint: str? = nil`.
- **No name in scope.** A parameter takes no name already in scope: not a top-level name of the package, a name the file imports (an `as` name included), a prelude function, or, in a local proc, a parameter or local of the proc around it. A proc's, a slot's, a local proc's and a proc written inline's parameters follow the one rule, `` `path` is already the package std:path `` (§12.6). Two parameters of one name stay `parameter "<name>" is declared twice`.
- **Locals.** A parameter is a local of the proc's body, and holds a copy of its argument. It is immutable unless it is declared `mut`, which makes it the caller's variable, as the next item says. A proc changes a copy of what it is given in a local of its own, `mut t := tries`, and changes that.
- **`mut` parameters.** `mut xs: list[str]` is the variable its caller passes with `mut`, `push(mut problems, "x")` (§3.7): an assignment to it, or to one of its fields or items at any depth, is made to that variable, and the caller sees it once the call returns (§2.12). It is positional and has no default, so `mut` stands first and takes no `~`: `mut ~xs: list[str]` and `mut xs: list[str] = [ ]` are errors. The proc's type marks it (§2.7), `fn.partial` cannot set it (§6.6), and neither a slot's parameter (§10.3), a tool's proc (§7.6) nor a script's `main` (§18.2) has one. A `mut` parameter that nothing changes is the `unused-mut` warning (§16.4), though passing it on with `mut` is a change.
- **Unread.** A parameter its proc never reads is the `unused-parameter` warning (§16.4): write it `_name` when it is unread on purpose, as `_run`. A `~` parameter is exempt, its name being part of the proc's type (§2.7), and a `mut` parameter the proc changes or passes on with `mut` is read.
- **No variadics.** A proc takes as many arguments as it declares parameters, and a list parameter takes many items.
- **`afk fmt`** writes `name := default` where the default's own type is exactly the parameter's, and keeps `name: T = default` where the type says more than the value.

<!-- validate: decl -->
```afk
Target :: enum { Staging, Production }

/// The wait between tries: longer on the shared build host.
///
/// Returns the pause to wait.
default_pause :: proc() -> duration {
  if os.hostname() == "build-01" { 30s } else { 5s }
}

retry :: proc(cmd: str, tries := 3, ~pause := default_pause()) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

ship :: proc(name: str, target: Target = Staging, ~into: str, ~notes: list[str] = []) {
  match exec(["./ship.sh", name, str.from_enum(target), into] |> list.concat(notes), timeout=30m) {
    Ok(_) => {}
    Err(r) => fail("ship #{name}: #{r.message}")
  }
}

nightly :: proc() {
  if !retry("cargo test --workspace", 5, pause=1m) { fail("the tests never passed") }
  ship("café — カフェ", into="/srv/releases")
  ship("web-ui", Production, into="/srv/releases", notes=["--tag", "nightly"])
}
```

`retry("cargo test")` makes 3 tries with 5 seconds between them, 30 on `build-01`, `retry("cargo test", 5)` makes 5, and `pause` is passed by name only: `pause=1m`.

**Errors**

- `` parameter `<name>` needs a type or a default `` (§2.11).
- `nil has no type of its own`, `cannot infer the item type of an empty list`, `cannot infer the value type of an empty map` or `cannot tell which enum .<Member> belongs to`, for a `:=` default that does not show its type. Hint: ``write `tries: T = default` ``, with the parameter's name.
- `required parameter cmd follows a defaulted one`. Hint: `move cmd before the defaulted parameters, or give it a default`.
- `positional parameter target follows a named-only one`. Hint: `move target before the ~ parameters`.
- `a default is a load-time value: literals, constants and calls of top-level procs and of the std functions that run at load`. Hint: `a default holds literals, constants, env.get(…), a named proc, and calls of top-level procs and of the std functions that run at load; compute anything else in the body`. For a default that names a definition, the hint names it: `agent "builder" is not known at load; drop the default and pass it, or name it in the body`.
- `sh() cannot run at load`, at the call, for a default that calls a std function that does not run at load (§5.2), as in `~stamp := sh("date")`. Hint: `a call at load runs the std functions that compute from their arguments, and env.get, os.platform and os.hostname; call sh in a slot`.
- `near() cannot run at load: a proc called at load is a top-level one, and near is local`, at the call, for a default that calls a local proc, directly or inside another call. Hint: `move near to the top level of the file`.
- `expected float, found int`, for `ratio: float = 1`, with a note at the parameter. Hint: `write 1.0`.
- `parameter "<name>" is declared twice`, with a note at the first. Hint: `rename one`.
- `` `<name>` is already <what> ``, for a parameter that takes a name already in scope (§4.3, §12.6), as `` `path` is already the package std:path ``, or `` `target` is already a parameter `` for a local proc's parameter named after one of the proc around it.
- `` `<name>` is not mut ``, for a change to a parameter not declared `mut` (§4.4). Hint: `copy it into a local with mut copy := tries, and change that`. For a parameter passed on with `mut`, the parameter as written with `mut` in front, as in `declare it mut tries: int`.
- `a mut parameter is positional`, for `mut ~xs: list[str]`. Hint: `drop the ~`.
- `a mut parameter takes no default`, for `mut xs: list[str] = [ ]` and `mut xs := [ ]`. Hint: `drop the default: mut xs: list[str]`, and for the second `write its type in place of the default: mut xs: T`.
- `parameter "<name>" is not lower_snake` (§1.5), and `"<word>" is a reserved word and cannot be a name` (§1.6).
- Warning: `` parameter `<name>` is never read ``, at the name, for a parameter of a proc, a local proc, an inline proc or a slot that its body never reads (§16.4's `unused-parameter`). Hint: `rename it _<name> if it is unread on purpose`. A name that starts with `_` is never reported, and neither is a `~` parameter.
- The errors of passing arguments are §3.7's.

### 6.3 Calling a proc

- `name(args)` calls a proc of the same package, `pkg.name(args)` one of another package. Arguments bind as §3.7 says.
- A call is an expression wherever its value fits: `if !retry("cargo test") { … }`. A proc that returns nothing is called as a statement only, and a proc that returns several values only on the right of a destructuring (§3.7).
- **Recursion.** A proc may call itself, directly or through other procs, and through a proc value (§6.4), a struct constant's proc field (§5.3) or a proc of another package. At most 256 proc calls are open at once on a run's path, the call being made included, so a call a slot or `main` makes is 1 deep. Every proc call counts, whether it recurses or not: a call by name, through a value, of a proc field written in place, or of the proc a `list` function calls (§14.24). A `parallel` branch (§4.11) and a tool call (§7.6) count on from the calls open where they start.
- **Past the limit.** The call that would be the 257th open one is a fault, at the call and before the proc runs: `is_even() nests 257 calls deep, past the limit of 256`, naming the proc as the run's tree does (§6.5). It fails the run as any fault does (§4.13), and no `match` or `ok(…) ??` catches it. 256 is the depth every other nesting reaches (§1.1, §5.2), so a proc that calls itself once for each level walks any value afkd holds, a `json.decode` document being at most 128 deep (§14.10). A list is walked with `for` (§4.6).
- **The call graph.** Whether a service or a script's `main` uses an agent (§7.5) follows every call its code may make: each named call, a parameter default's included, each slot that names a proc (§10.3), each proc field a struct constant writes in place (§5.3), and each call through a proc value to every proc used as a value that fits its type (§6.4). A cycle in the graph is no error.
- **Failure.** A proc whose body fails fails its caller, and the run: the caller cannot catch it (§4.13). A failed result it returns, such as a program's, is the caller's to read.
- **At load.** A constant, a setting or a parameter's default may call a proc, which then runs at load, on the machine that loads the config (§5.2). It and every proc it calls only compute: no command, no std function but those that run at load (§14), no agent, and no local definition in its body. A proc called there may call itself, under the load's own bound on nesting (§5.2).

<!-- validate: decl -->
```afk
ROOTS :: ["/srv/blog", "/srv/web ui", "/srv/日本語"]

build :: proc(root: str) -> result[afkd.Process_Result, afkd.Process_Error] {
  exec(["make", "-C", root], timeout=30m)
}

build_all :: proc() -> int {
  mut failed := 0
  for root in ROOTS {
    match build(root) {
      Ok(_) => {}
      Err(e) => {
        failed = failed + 1
        $ echo "#{root}: #{e.message}"
      }
    }
  }
  failed
}
```

`count` calls itself once for each level of a tree, and `is_even` and `is_odd` call each other:

<!-- validate: decl -->
```afk
Tree :: struct {
  name: str,
  children: list[Tree],
}

count :: proc(tree: Tree) -> int {
  mut total := 1
  for child in tree.children {
    total = total + count(child)
  }
  total
}

is_even :: proc(n: int) -> bool {
  if n == 0 { return true }
  is_odd(n - 1)
}

is_odd :: proc(n: int) -> bool {
  if n == 0 { return false }
  is_even(n - 1)
}
```

Called from a slot, `is_even(255)` opens 256 calls and gives `false`, and `is_even(256)` fails the run at its 257th call, `is_even(0)`.

**Errors**

- Fails the run: `is_even() nests 257 calls deep, past the limit of 256`, at the call past the limit, the proc named as the run's tree names it, `shared.is_even()` for package shared's (§6.5).
- `<callee> returns nothing, so it is a statement only`, and `<callee> returns 2 values, where one value is expected` (§3.7).
- `package shared has no name "<name>"` (§3.6).

### 6.4 Procs as values

A named proc is a value of its whole proc type (§2.7) wherever a value of that type is expected: an argument, a return value, an assignment, a list or map item, a struct field, a constant, a parameter's default, and a struct constant's proc field, which names it bare. A proc written inline, with no name, is a value too, made when the code around it runs, which copies in the locals it reads.

```text
inline_proc   = 'proc' '(' [ inline_params ] ')' [ '->' returns ] block
inline_params = inline_param { ',' inline_param } [ ',' ]
inline_param  = [ '~' ] identifier [ ':' type ]
```

An inline proc is a `proc(…) { … }` with a block after its parameters and `->` type, where a value stands; with no block it is a proc type (§2.7). Its `returns` is §6.1's whole list only on the right of `:=`, `=` or `return`; written as an argument, a list item or a field it is one type (see Written inline). Its parameters are a declared proc's (§6.1) but for their types, which may be left out where the proc type it fits gives them, and a default, which none takes: a default is read at load, where no copy exists.

- A top-level proc, an imported one (`deploy.ship`) and a local proc in scope are values. A value is known at load, as the definition it names is.
- `f := retry` gives `f` the proc's whole type, its `~` parameters and defaults included: `retry` of §6.2 is a `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`. So every call that loads on `retry` loads on `f` and binds the same way, and every call that fails on one fails on the other with the same message.
- **Where a type is written,** a proc fits it by §2.7: the same parameters and returns, and a default for every parameter the type marks `= _`. `retry` fits `proc(cmd: str, tries: int) -> bool` too, whose calls always pass `tries`, and a proc with no default for `tries` does not fit `proc(cmd: str, tries: int = _) -> bool`.
- **Bound procs.** `fn.partial(p, name=value, …)` is a value of `p`'s type less the parameters it sets (§6.6): `fn.partial(comment, card=card)` is a `proc(text: str) -> str`.
- **Only procs.** Prelude and std functions, plugin actions and withables are not values: naming one where a value is expected is an error, and the hint calls it. `int.to_str`, `float.to_str` and `bool.to_str` are the three std functions that are also values (§14.9). The `list` functions that take a proc value call it on each item (§14.24), and `fn` composes two or sets some of one's parameters (§14.21). An agent is a value of its own type (§2.8), never a proc value, so one where a proc value is expected is a type mismatch.
- **Written inline.** `proc(params) -> T { body }` with no name is an expression wherever a proc value stands: an argument, the right side of `:=` or `=`, a `return`, a struct field, a list item. Its body is a block, and its last expression is its value as a block's is (§4.1). It is made each time the code around it runs, as `x := 1` is, where `X :: 1` and a `name :: proc(…)` are bound at load (§5.4). Only code makes one: a constant, a setting and a parameter's default hold a named proc, and one written inline there is an error.
- **Return types of an inline proc.** On the right of `:=`, `=` or `return` it takes the whole list up to its `{`, so `split := proc(n: str) -> int, str { … }` is a proc of two values, destructured when called and passed by its name. As an argument, a list item or a field it reads the one type after its `->`, so a second one is an error, and `proc(…) -> A, B {` there is always an inline proc, never a proc type followed by a struct literal. Make it a local first, `name := proc(…) -> A, B { … }`, and pass `name`.
- **Copies.** An inline proc may read the locals and parameters of the code around it: `keep := proc(n: str) -> bool { str.starts_with(n, prefix) }`. Each one it reads is copied into the proc value when the value is made, so a later change to the local is not seen, as every value is copied (§2.12), and the proc reads its own copy as a local. Its copies are the names it reads, in the order it first reads them. A proc written inside another copies for the outer one, too, what the inner reads of the code around the outer. Assigning to a copy inside the proc, through its name, a field of it or `map.delete`, is an error, whether the local is `mut` or not: `mut own := prefix` makes a local of the proc's own to change. Its own parameters and locals take no name of a local around it (§7.2), which keeps its copies unambiguous. It may read `self` in a service's slot and the type parameters of the proc around it, as that code does, which are not copies.
- **Left-out types.** An inline proc's parameter and return types may be left out where the proc type it fits gives them, as `list.filter(names, proc(n) { len(n) > 3 })` reads `n: str` and `-> bool` from `list.filter` (§14.24): where a struct field, a declared return, a list item, a typed local, the place an `=` changes or a parameter of a proc has a proc type, too. Where the type leaves its return open, `list.map`'s `U`, `list.sort_by`'s `K` and `fn.compose`'s `C` (§14.21), a left-out `->` is the type of the body's last expression, and a `return` with a value in the proc is an error, since it has no type to be checked against. Where no proc type is expected, as after `:=`, every parameter's type is written, and a proc that leaves out its `->` returns nothing, as a declared one does.
- **A proc that reads nothing.** `name := proc(…) { … }` whose proc reads no local or parameter of the code around it, no `self` and no type parameter, runs as written and is the `proc-reads-no-locals` warning (§16.4): `name :: proc(…) { … }` declares the same proc at load. One passed straight as an argument, returned or put in a field is not reported.
- **Identity and tracing.** The proc is loaded under `<holder>::proc@<line>` (§5.4), and a call through its value is a node of the run's tree named so (§17.7). An agent's `~tools` takes its procs by name (§9.8), so an inline proc there is refused, as a bound one is (§6.6).
- **No closures over variables.** A proc declared with `::` captures nothing (§5.4), so its value carries no state of the code around it. An inline proc carries copies of the values it read when it was made, and a bound proc the values bound (§6.6): neither shares a variable with the code around it.
- **Calls through a value.** `step(dir)` or `c.run(dir)` calls the proc the value holds, in the caller's context (§6.5), its arguments bound as a direct call's are (§3.7). A parameter the value's type marks `= _` may be left out, and the proc the value holds fills it with its own default, so two procs of one type with different defaults each use their own. For the call graph (§6.3), it reaches every proc that the program uses as a value anywhere, in any package, whose type fits the value's.
- A proc value never compares and never interpolates; a `proc(…)?` compares only with `nil` (§2.7).

<!-- validate: decl -->
```afk
Check :: struct {
  name: str,
  run: proc(dir: str) -> bool,
}

CHECKS :: [Check{ name: "lint", run: lint }, Check{ name: "test", run: run_tests }]

lint :: proc(dir: str) -> bool {
  match exec(["make", "-C", dir, "lint"]) {
    Ok(_) => true
    Err(_) => false
  }
}

run_tests :: proc(dir: str) -> bool {
  match exec(["cargo", "test", "--manifest-path", "#{dir}/Cargo.toml"], timeout=30m) {
    Ok(_) => true
    Err(_) => false
  }
}

retry_with :: proc(step: proc(dir: str) -> bool, dir: str, tries := 3) -> bool {
  for _ in 0..<tries {
    if step(dir) { return true }
  }
  false
}

run_all :: proc(dir: str, on_fail: proc(name: str)? = nil) {
  for c in CHECKS {
    if !retry_with(c.run, dir) {
      if on_fail != nil { on_fail(c.name) }
      fail("#{c.name} failed in #{dir} — 失敗")
    }
  }
}
```

A value is called as the proc it holds is: `f` and `step` below leave out what `retry` may leave out, and pass `pause` by name.

<!-- validate: decl -->
```afk
retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd, timeout=20m) {
      Ok(_) => return true
      Err(_) => {}
    }
    time.sleep(pause)
  }
  false
}

run_tests :: proc(step: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool) {
  if !step("cargo test --workspace", pause=1m) {
    fail("the tests never passed")
  }
}

nightly :: proc() {
  f := retry
  _ = f("cargo build")
  _ = f("cargo test", 5, pause=1m)
  run_tests(retry)
}
```

A proc written inline reads `prefix` and `min` below, and copies each when it is made: `keep` sees the `prefix` it had on that line, `"ü"`, not the `"ä"` the local holds when `keep` is called. The other two read nothing of the code around them and take their types from `list.filter` and from the declared return.

<!-- validate: decl -->
```afk
import "std:list"
import "std:str"

longer :: proc(min: int) -> proc(text: str) -> bool {
  proc(text) { len(text) > min }
}

titled :: proc(cards: list[str], min: int) -> list[str] {
  mut prefix := "ü"
  keep := proc(n: str) -> bool { n |> str.starts_with(prefix) && len(n) > min }
  prefix = "ä"
  short := cards |> list.filter(proc(n) { len(n) <= min })
  long := longer(min)
  _ = long(prefix)
  _ = short
  cards |> list.filter(keep)
}
```

**Errors**

- `cannot tell the type of n`, for a parameter of an inline proc that leaves its type out where no proc type is expected, as after `:=`. Hint: `write it, proc(n: str) -> bool { … }`.
- `cannot tell the type this proc returns`, for a `return` with a value in an inline proc whose type leaves its return open. Hint: `write it after ->, as in proc(n: str) -> int { … }`. A `return` with a value where the proc leaves out `->` and no proc type is expected is `this proc declares no return type, so return takes no value`.
- `prefix is a copy the proc took when it was made, and cannot be assigned`, for an assignment to a local the inline proc reads of the code around it. Hint: `copy it into a local of the proc's own, as in mut own := prefix, and change that`.
- `an inline proc here returns at most one type`, for `proc(n: str) -> int, str { … }` as an argument, a list item or a field, at the list of return types. Hint: `make it a local first, name := proc(n: str) -> int, str { … }, and pass name`, the header as written.
- `a proc written inline takes no default`. Hint: `pass the value in, or declare the proc with ::`.
- `a proc written inline is made when code runs, so a setting or a default cannot hold one`. Hint: `declare it with ::, name :: proc(…) { … }, and use its name`. In a constant it is `a constant must be known at load: a proc written inline is not` (§5.2).
- `this proc returns bool, but its last line gives nothing`, and the mismatch of a last expression of another type, for an inline proc whose type, written or read, returns one value, as for a declared proc (§6.1).
- `expected proc(dir: str) -> bool, found proc(dir: str, tries: int = _) -> bool`, for a proc whose defaulted parameters make it another type.
- `expected proc(c: str, t: int = _) -> bool, found proc(cmd: str, tries: int) -> bool`, for a proc without a default the type marks, with the note and hint of §2.7.
- The errors of a call through a value are a direct call's (§3.7), as in `missing argument via of n` or `tries is positional`.
- `prelude function "sh" is not a value`, and `fs.read_file is a function`. Hint: `call it: sh(…)`.
- `kanban.comment is an action of plugin kanban, not a value`. Hint: `call it: kanban.comment(…)`.
- `expected proc(x: str) -> result[str, claude.Error], found claude.Agent`, for an agent where a proc value goes.
- `cannot call on_fail, a proc(name: str)?, which may be nil`. Hint: `on_fail may be nil: check it first with if on_fail != nil { … }, or give a fallback: on_fail ?? …`.
- `proc(dir: str) -> bool values cannot be compared` (§2.7).

### 6.5 Context and tracing

A proc has no context of its own: it runs in the one its caller set up.

- **Its caller's scopes.** A proc runs in the service's `work_dir`, `env` and `jail` (§10.2), inside every `with` scope and `jailed` block its call stands in (§4.12, §8.2), and in the current directory a `with git.worktree(…)` moved to. So a service's jail confines every proc it calls, and every agent those procs call.
- **No `self`.** `self` is lexical to a service's own slots (§10.7). A proc that needs the service takes it as a parameter, `s: afkd.Service`, and a proc that needs run data takes `run: afkd.Run`.
- **No run by itself.** A proc that takes an `afkd.Run` is called from a slot that has one (§10.3).
- **Tracing.** Each call is a node of the run's tree, labelled with the proc's name, `pkg.proc`, or the plain name in package main, and the arguments the call was given, `add(1, 10)`, with its duration and outcome (§17.7). A local proc's node carries the name it was written under (§5.4), a proc written inline's the name of what holds it and its line (§6.4), a struct constant's proc field its key (§5.3), and a call through a proc value the name of the proc it holds and the arguments that call wrote.
- **A tool call is its caller's.** A proc an agent calls as a tool (§7.6) runs in the context of the call that sent to the agent: its work dir, env, jail and scopes, and its node is under the agent's.

<!-- validate: decl -->
```afk
report :: proc(s: afkd.Service, run: afkd.Run, outcome: afkd.Outcome) {
  if outcome.error == nil { return }
  $ ./notify.sh "#{s.name} failed in #{duration.to_str(outcome.duration)}: #{outcome.error.message}" #{run.scratch_dir}
}

publish :: proc(dir: str) {
  jailed repo_jail {
    match exec(["./publish.sh", dir], timeout=15m) {
      Ok(_) => {}
      Err(r) => fail("publish #{dir}: #{r.message}")
    }
  }
}
```

**Errors**

- `self is valid only in a service's own slots`, in a proc. Hint: `a proc takes the service as a parameter, such as s: afkd.Service, and the slot passes self` (§10.7).
- `proc "<name>" takes an afkd.Run, and on_start has no run` (§10.3).
- `unknown name "run"`, for run data a proc did not take as a parameter. Hint: `there is no run namespace: run data is a run slot's first parameter, as in on_run proc(run) { … }, and a proc takes it as run: afkd.Run`.

### 6.6 `fn.partial`

`fn.partial(p, name=value, …)`, of `import "std:fn"` (§14.21), sets some of proc `p`'s parameters and gives a proc value of the rest. With `comment :: proc(card: Card, text: str) -> str`, `f := fn.partial(comment, card=card)` is a `proc(text: str) -> str`, and `f("hello")` calls `comment(card, "hello")`.

- **`p` is a proc, by its name.** A top-level proc, an imported one (`deploy.ship`) or a local proc in scope (§5.4). `fn.partial` sets parameters by the names `p`'s declaration writes, and a proc type keeps no positional parameter's name (§2.7), so a value of a proc type, a parameter, a local or a field, is refused, and so is anything that is no proc.
- **Each parameter by name.** Every other argument sets one of `p`'s parameters, positional or named-only, by name, to a value of its type: `text="hi"`, or `card=card` for the `card` in scope (§3.7). Each is set once, in any order.
- **The rest is the value's type.** The value is a `proc(…)` of the parameters left unset, in order, each as `p`'s type writes it, and of `p`'s return types: `fn.partial(notify, text="hi")` is a `proc(~via: str, ~loud: bool = _) -> str`. A default counts, as it does for `p` itself (§6.4), and `fn.partial(p)`, which sets nothing, is `p`'s value.
- **Copies, not variables.** The values are evaluated when `fn.partial` runs, left to right, and copied (§2.12): a later assignment to `card` does not reach `f`. A bound proc carries the values bound and nothing else, so a proc value is still no closure (§6.4).
- **A `mut` parameter stays unset.** `fn.partial` cannot set a `mut` parameter (§6.2), which is the caller's variable and no value to bind. The value keeps it, marked in its type (§2.7), and a call through the value passes a variable with `mut` (§3.7): with `push_tagged :: proc(mut xs: list[str], tag: str, x: str)`, `fn.partial(push_tagged, tag="🦀")` is a `proc(mut xs: list[str], x: str)`.
- **Wherever a proc value goes.** An argument, a return value, a local, a list or map item, a struct field. An `fn.partial` whose values are all known at load is known at load itself, so a constant or a parameter's default may hold one: `PAGER :: fn.partial(notify, via="pager", loud=true)`.
- **Calls through it.** A call runs `p` with the values bound and the call's arguments, bound as for any proc value (§6.4), in the caller's context, and its node is named after `p` (§6.5). `fn.partial(p, …)` uses `p` as a value of the type it gives, so in the call graph a call through a value of that type reaches `p` (§6.3).

<!-- validate: decl -->
```afk
import "std:fn"

Card :: struct { id: str, title: str }

comment :: proc(card: Card, text: str) -> str {
  "#{card.id}: #{text}"
}

notify :: proc(text: str, ~via: str, ~loud := false) -> str {
  if loud { return "#{via}! #{text}" }
  "#{via}: #{text}"
}

PAGER :: fn.partial(notify, via="pager", loud=true)

announce :: proc(say: proc(text: str) -> str, text: str) {
  $ echo #{say(text)}
}

claimed :: proc(card: Card) {
  mut current := card
  f := fn.partial(comment, card=current)
  current = Card{ id: "other", title: "日本 ✓" }
  announce(f, "claimed")
  announce(PAGER, "up — 起動")
}

push_tagged :: proc(mut xs: list[str], tag: str, x: str) {
  list.push(mut xs, "#{tag} #{x}")
}

tagged :: proc() -> int {
  mut names: list[str] = []
  g := fn.partial(push_tagged, tag="🦀")
  g(mut names, "日本")
  len(names)
}
```

`announce(f, "claimed")` prints the `id` of the card `claimed` was passed: the assignment after the `fn.partial` does not reach `f`. `tagged()` gives 1: the call through `g` passes `names` with `mut`.

**Errors**

- `fn.partial's first argument is a proc, and 3 is an int`. Hint: `name a proc declared with ::, as in fn.partial(comment, card=card)`. For a value of a proc type, `fn.partial's first argument is a proc, and check is a proc(dir: str) -> bool value`, whose hint adds `: a proc value's type keeps no positional parameter names`.
- `missing argument p of fn.partial`, for `fn.partial()`, with the same hint; and `p is positional`, for `fn.partial(p=comment)`. Hint: `pass it in its place`.
- `comment has no parameter "crad"`. Hint: `did you mean "card"?`, else `its parameters are card and text`.
- `fn.partial sets card twice`, with a note at the first. Hint: `drop one of them`.
- `fn.partial cannot set mut xs`, for `fn.partial(push, xs=names)`. Hint: `a mut parameter is the caller's variable: pass it mut where the value is called`.
- `` `mut` passes a variable only to a mut parameter ``, for a `mut` before an argument of `fn.partial` (§3.7). Hint: `drop the mut`.
- `fn.partial sets each parameter by name`, for `fn.partial(comment, card)`. Hint: `write card=card`, the parameter in the argument's place, or `write card="c-1"`; past the last positional parameter, `its parameters are card and text`.
- `a named argument takes no ~`, for `fn.partial(comment, ~card=c)` (§3.7).
- `expected str, found int`, for `fn.partial(comment, text=5)`, with the note `parameter text of comment is declared here`.
- `fn.partial is a function`, for `fn.partial` read without a call. Hint: `call it: fn.partial(…)` (§14.21).

### 6.7 Type parameters

A proc takes type parameters in brackets after its name, so one proc works over any type, as `list[T]` (§2.3), the reply type of `ask critic[T](…)` (§7.4) and `json.decode[T]` (§14.10) do: `first[T] :: proc(xs: list[T]) -> T?`. The brackets go on the name, not after `proc`, since the type parameters hold for the whole of what `::` binds.

- **Declaring them.** Each is named as a type is (§1.5), `T`, `Item`, `Key`, and the brackets hold one or more, `pair[A, B] :: proc(…)`. Only a top-level proc with a block takes them. A local definition inside the proc reads none of them, as it captures nothing (§5.4).
- **Inside the proc** a type parameter goes wherever a type is written: a parameter, a return, a local's annotation, `list[T]`, `map[str, T]`, `T?`, `result[T, E]`, a proc type. A type parameter takes no name of the package, of an import or of a retired type word (`List`, `Map`, `Result`), which every written type reads as the global type, so its name there is never in doubt; and no local definition in the proc takes a type parameter's name, `` `T` is already a type parameter of first `` (§12.6). It is no map's key: `map[T, int]` is `T cannot key a map` (§2.3).
- **What a `T` allows.** The body may do with a `T` only what every type allows: pass it, store it, return it, put it in a list or a map. A `T` fits only a `T`, so `1` returned under `-> T` is a mismatch. Arithmetic, a comparison, a field, interpolation, and what needs JSON data, `json.encode` and a call's reply type, are load errors at the proc, whether or not anything calls it.
- **Calling it.** A call writes the types in brackets before its arguments, `first[int](nums)`, `pair[int, str](1, "Zoë")`: one for each type parameter, in the order the proc declares them. It may leave them out where they can be read. One in a parameter's type is read off the argument passed for it, and a later argument is checked against the type read. One that only the return types name is read from the type the call's value is expected to have, wherever that type is known: an annotated local, `blank: list[str] = empty()`, an assignment to a local or a field of a known type, a `return` or the last value under the proc's declared return, an argument for a parameter of a known type, a field in a struct literal, and an item of a list or a value of a map of a known type. Through `??` into an annotated local, and through `ok(…) ??`, it is read as `json.decode`'s is (§14.10): `fallback: str = none() ?? "nobody"`. The arguments are read first, so when they and the expected type disagree, the error is the usual mismatch at the call, `expected list[str], found list[int]`. Where nothing gives the type, `rows := empty()`, it is the error below.
- **As a value.** Passed as a value, it takes its types from the proc type it fits: an argument for a parameter of a proc type, an annotated local, a return, a list item of a known type, and the proc a `list` function takes (§14.24), whose parameter's type is the list's item type, `list.map(names, wrap)`. A value read at load takes its types the same way: a struct field or list item of a known type in a constant (§5.2) or a setting, a parameter's default under its parameter's type, and a slot that names it (§10.3) under the slot's signature. `fn.partial` (§6.6), an agent's `tools` (§7.6) and a script's `main` (§18.2) take a proc whose every type is known.
- **Built once per list of types.** A proc with type parameters is built once for each list of types its uses give it, an instance, which the run tree names by its types: `first[str]`, `shared.first[list[int]]`, and `#2` after one written alike. A use inside another such proc takes the types that proc's instance gives it. Inside an instance, `json.decode[T](text)` reads the text as the instance's `T`, so `nums: list[int] = ok(parse(raw)) ?? [ ]` with `parse[T] :: proc(text: str) -> result[T, json.Error] { json.decode[T](text) }` decodes a `list[int]`. A type that nests deeper than 32 levels or is made of more than 256 types is not built, and a load builds at most 1024 instances. A proc no use gives types is built for none, and a local definition inside one is built once, under the proc's own identity.

<!-- validate: decl -->
```afk
import "std:list"

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

pair[A, B] :: proc(a: A, b: B) -> B, A {
  return b, a
}

none[T] :: proc() -> T? {
  nil
}

wrap[T] :: proc(x: T) -> list[T] {
  [x]
}

empty[T] :: proc() -> list[T] {
  []
}

show :: proc(names: list[str], nums: list[int]) {
  name := first(names) ?? "-"
  n := first[int](nums) ?? 0
  b, a := pair[int, str](n, name)
  fallback: str = none() ?? "nobody"
  blank: list[str] = empty()
  wrapped := names |> list.map(wrap)
  $ echo "#{name} #{int.to_str(n)} #{b} #{int.to_str(a)} #{fallback} #{int.to_str(len(blank))} #{int.to_str(len(wrapped))}"
}
```

`first(names)` reads `T` as `str` off `names`, `first[int](nums)` writes it, `none()` reads it from `fallback`'s type, and `empty()` from `blank`'s.

**Errors**

- `cannot tell which type T of none is`, for `rows := none() ?? [ ]`, where nothing gives `T`; `cannot tell which types A and B of convert are` for several. Hint: `write it in brackets, none[str](…), or give the local the value goes to through ?? a type`. Named as a value where no proc type is expected, `f := first`, the hint is `pass first where a proc type is expected, as in list.map(names, first), or give the local a proc type`; in a constant, `PICK :: first`, it is `put first where a proc type is written, such as a struct field of one`; as an untyped parameter's default, `by := first`, `give the parameter a proc type with every type parameter in it`; and named in a slot whose signature gives no `T`, `on_run handle` with `handle[T] :: proc(run: afkd.Run)`, `T is in none of handle's parameters or returns, so on_run cannot give it: drop it from the brackets`.
- `cannot apply + to T and int`, for `x + 1` with `x: T`, and alike `T has no field "name"`, `T values cannot be compared` and `cannot interpolate a T`. Hint: `T is a type parameter of first, so a T is only passed, stored, returned or put in a list or a map`.
- `json.decode in parse reads JSON data, not an afkd.Run`, at the use that gives `parse` a `T` that is not JSON data, with the note `here T of parse is afkd.Run`, and `, through again` for each such proc it passed through. Hint: `give parse a type that is JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- `deep is given a type that nests deeper than 32 levels`, at the use that would build it, such as `deep([ x ])` in `deep[T] :: proc(x: T)`, and `grow is given a type that is made of more than 256 types`, for one that holds its `T` twice and doubles with each call. Hint: `pass deep a value of a type that does not grow with each call`.
- `building spread[map[str, list[int]]] would make more than 1024 procs from type parameters`. Hint: `call procs with type parameters with fewer types, or write a proc out for the types that need one`.
- `first takes 1 type in its brackets, found 2`. Hint: `write one type for each of T, in order`. `helper takes no type in brackets`, after a proc that takes none. Hint: `drop the brackets: helper(…)`. `the brackets after first hold its types`, for `first[1](xs)`. Hint: `write a type, as in first[str](…)`.
- `type parameters are written only on a proc, a struct or a type alias`, for `LIMIT[T] :: 3`; `the brackets after nothing name no type parameter`, for `nothing[]`; `type parameter "T" of twice is declared twice`; `a proc with type parameters is declared at the top level`, for one in a block; `type parameter "T" of keep cannot be read in a local definition`.
- `` `<name>` is already <what> ``, for a type parameter named after a top-level name of the package, a name the file imports or a local definition in scope, as `` `Item` is already a top-level name of package main ``, and `"List" is read as the global type list and cannot be declared`, for a retired type word. Hint: `give it another name`, and `pick another name` for the retired word.
- `` `T` is already a type parameter of first ``, for a local definition in the proc named after one of its type parameters, or after one of a proc around it, with the note `declared here (…)` at the parameter. Hint: `give it another name`.
- `fn.partial takes a proc without type parameters, and first has T`, and `a tool's proc takes no type parameters, and first has T`.

## 7. Agents and replies

### 7.1 Making an agent

```text
agent_decl = identifier '::' 'agent' '(' qualified_name ')' [ body ]
agent_local = identifier ':=' agent_call
agent_call = identifier '.' agent_member '(' [ named_args ] ')'
agent_member = 'agent' | identifier '_agent'
```

An agent is a named, pre-tuned AI worker with a deadline. Code asks it with a prompt, `ask critic(prompt)`, and reads the result: its reply, or why it failed (§7.3). `::` declares an agent as a block, `name :: agent(claude) { … }`, its kind in parentheses and its settings its lines, at the top level and in any block alike (§5.4); a local is made by the call alone, `name := claude.agent(…)`. An agent takes no reply type: each call names its own, `ask critic[T](prompt)` (§7.3), and replies with text without one.

- `name :: agent(claude) { model "opus" }`. The block names the worker kind in parentheses, and its lines are the agent's settings (§5.3). A block with none makes an agent of every default: `reviewer :: agent(claude)`.
- **No reply type.** A block takes no `-> T`, and the call that makes a local takes no brackets, `claude.agent[T](…)`: the type of a reply is written at each call, `ask critic[T](prompt)` (§7.3, §7.4). Each is the error `an agent takes no reply type`.
- `name := claude.agent(model="opus")`. The call names the worker kind, and its named arguments are the local's settings (§7.2). A call with none makes an agent of every default: `reviewer := claude.agent()`.
- **A constant.** Declared with `::`, an agent is a constant (§5.2), at the top level or in a block (§5.4). Its settings are known at load, and it keeps its identity, such as `review::critic`, that the run tree and its conversations are keyed by (§5.4, §7.5). It is a block everywhere: `critic :: claude.agent(…)` is an error, at the top level and in a proc's block alike.
- **A local.** Declared with `:=`, an agent is a local (§4.3) whose arguments may be any values of their types, such as a model the code picked: `writer := claude.agent(model=model)`. The call makes the agent each time it runs, and a value §7.2 refuses fails the run then with §7.2's message, as a `timeout` of `0s` does. The agent's identity is the one a local definition of its name would have (§5.4), `pick::writer` in a proc `pick`, which the run tree names its calls by. A local keeps no conversation: its `session` is `Fresh`, and a session made on it takes no key (§7.5).
- **Only as the value of a `:=` local.** The call makes an agent only as the whole value of a `:=` local, since an agent is known by its name: passed, returned, assigned or listed, it is an error, and so is `name :: claude.agent(…)`, which is a block's to write.
- **Compiled-in kinds.** `claude.agent(…)` comes from `import "ai:claude"` and `codex.agent(…)` from `import "ai:codex"`. A file writes the call under the name its import binds, so one that imports `"ai:claude" as claude_agent` writes `claude_agent.agent(…)`. Neither name is reserved.
- **Plugin kinds.** A plugin that provides worker kinds makes agents of them in the files that import it: `echoer.agent(…)` for the kind its manifest marks main, and `echoer.deep_agent(…)` for any other. How a manifest declares a kind is §13.4's.
- **What makes an agent.** `claude.agent(…)` and `codex.agent(…)` make one, and so does a call of that shape whose leaf is an agent package or a plugin the file imports, or a name nothing binds, which is an unknown kind. Where the leaf is a declaration of the file's package, a package, a conf pack, a std package that provides no agent kind, a parameter or a local, the call is a call like any other: declared with `::`, it is a constant (§5.2), so `K :: team.new_agent()` is an error, since a constant cannot hold a call, and so is `K :: TEAM.agent()` where the package declares a constant `TEAM`.
- An agent's name is `lower_snake`.
- **Descriptions.** `///` lines directly above an agent declared as a block are its description (§1.2).
- An agent is a value of its kind's agent type: `claude.Agent`, `codex.Agent`, `echoer.Agent` for a plugin's main kind and `echoer.Deep_Agent` for its kind `deep` (§2.8). There is no kind-neutral agent type, so a parameter that takes an agent names its kind.

```afk
import "ai:claude"
import "ai:codex"

import "@local/echoer"

builder :: agent(claude) {
  timeout         4h
  model           "opus"
  effort          High
  permission_mode Bypass_Permissions
  allow           "Bash", "Edit", "Read", "Write"
}

reviewer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  High
}

counter :: agent(echoer) { model "small" }

quick :: agent(claude)

pick :: proc(model: str) -> str {
  writer := claude.agent(model=model, timeout=20m)

  ok(ask writer("write one line about #{model}")) ?? fail("no line")
}
```

**Errors**

- `agent kind claude is not imported in this file`, with the note `a name from a std collection needs its import in each file that uses it`. Hint: `add import "ai:claude" at the top of the file`.
- `unknown agent kind "<callee>"`, as in `unknown agent kind "clade.agent"`. Hint: `did you mean "claude.agent"?`. For a kind imported under another name it is `this file imports "ai:claude" as claude_agent: write claude_agent.agent(…)`, and for a plugin that is not imported `no plugin named kanban is imported in this file: add import "@acme/kanban"`.
- `plugin kanban marks no main agent kind`, for `kanban.agent(…)`. Hint: `name one of its kinds: kanban.fast_agent(…)`.
- `kanban.pr_agent is a service kind, not an agent kind`. Hint: `declare a service of it: service(kanban.pr)`.
- `an agent declared with :: is a block: agent(claude) { … }`, for an agent declared with `::` and made by its call, at the top level or in a proc's block, `critic :: claude.agent(model="opus", effort=High)`, on the callee and its brackets. Hint: `write critic :: agent(claude) { model "opus"; effort High }`, the block on one line with each argument a setting: a member as its word, a list as its items, and a value over several lines as `…`. A kind the file does not import, or one not found, is that error alone.
- `a local agent is made by a call: claude.agent(…)`, for an agent's block written as a local's value, `finder := agent(claude) { … }`. Hint: `write finder := claude.agent(model="sonnet", effort=High)`, the call with each setting an argument: a word as its member, a list in brackets, a `tools` of strings in `allow`, and a value over several lines as `…`.
- `an agent takes no reply type`, for the `-> T` of an agent block, `critic :: agent(claude) -> list[Bad_File] { … }`, at the arrow and the type. Hint, built from the block as written: `drop the -> and its type, and name it at each call: ask critic[list[Bad_File]](…)`; for an agent of a plugin's kind, whose calls take no type (§7.3), only `drop the -> and its type`.
- `an agent takes no reply type`, for the brackets of the call that makes an agent, `claude.agent[T](…)`, a local's or the `::` call above, at the brackets. Hint, built from the agent's name and the type as written: `drop the brackets, and name the type at each call: ask finder[int](…)` for `finder := claude.agent[int](…)`; for a plugin's kind, only `drop the brackets`.
- `the brackets after claude.agent hold its reply type`, for brackets that hold no type. Hint: `drop the brackets: claude.agent(…)`.
- `a constant must be known at load: a call is not`, for an argument such as `ok(fs.read_file("model.txt")) ?? "opus"` (§5.2), and `parameter "model" cannot be read in a local definition` for one a block's agent reads from its proc (§5.4). A local made with `:=` takes either.
- `claude.agent(…) makes an agent only as the value of a := local`, for the call passed, returned, assigned or listed. Hint: `make it on a line of its own: a := claude.agent(…)`.
- `a local agent cannot keep a conversation`, at a local's `session` other than `Fresh`. Hint, the local declared as a constant, the block with the local's settings: `declare it with ::, as in writer :: agent(claude) { model "opus"; session Shared }`, written as the block hint above writes it.
- Fails the run, for a local's argument known only when the call runs: `timeout must be longer than 0s`, and the refusals of `allow` and `deny` in §7.2, without their hints, a plugin kind named by its install name and kind, as in `@local/echoer.deep takes no rules in deny`.
- `agent "<name>" is not lower_snake` (§1.5).

### 7.2 Agent settings

The call's arguments are the agent's settings, each named-only:

| Argument | Kinds | Type | Default | Notes |
| --- | --- | --- | --- | --- |
| `timeout` | every kind | `duration` | `1h` | the deadline of one call; above `0s` |
| `skills` | every kind | `list[str]` | `[ ]` | skill names, resolved as below |
| `session` | every kind | `Fresh`, `Per_Item` or `Shared` | `Fresh` | which conversation a call to the agent continues (§7.5) |
| `model` | `claude`, `codex` | `str` | the vendor's | passed to the vendor as written |
| `effort` | `claude` | `claude.Effort`: `Low`, `Medium`, `High`, `Xhigh` or `Max` | the vendor's | the CLI is given its own spelling, `--effort high` |
| `effort` | `codex` | `codex.Effort`: `Minimal`, `Low`, `Medium`, `High` or `Xhigh` | the vendor's | the CLI is given its own spelling, `model_reasoning_effort=high` |
| `permission_mode` | `claude` | `Accept_Edits`, `Auto`, `Bypass_Permissions`, `Dont_Ask`, `Manual` or `Plan` | none passed | the CLI is given its own spelling, `--permission-mode bypassPermissions` |
| `allow` | `claude` | `list[str]` | every tool | tool names and permission rules: the built-in and MCP tools the agent has, and what it may use |
| `deny` | `claude` | `list[str]` | none passed | tool names and rules it may never use; wins over `allow` in every mode, `Bypass_Permissions` included |
| `tools` | `claude`, `codex` | any expression of a list of procs | none | the procs the agent may call as tools (§7.6) |

- **An argument is the kind's.** An argument the agent's kind does not take is an error. A plugin kind takes the settings its manifest declares, beside the three every kind has, and one the manifest marks `required` must be passed; `timeout`, `skills` and `session` are always afkd's, even where a manifest declares a key of the same name.
- **By name.** Every argument is named-only, so a positional one is §3.7's argument error.
- **A call overrides four.** A call to the agent may pass `timeout`, on every kind, and `model`, `effort` and `tools`, on `claude` and `codex`, for that one call (§7.3). The others are the agent's alone.
- **Enums.** A setting of words takes a member, written as an expression writes one: `effort=High`, `session=Shared`, `permission_mode=Bypass_Permissions`. `effort` takes its kind's enum, `claude.Effort` or `codex.Effort` (§2.8), so a constant or a parameter of that type passes one too: `effort=THOROUGH`, with `THOROUGH :: claude.Effort.High`. `session`, `permission_mode` and a plugin's word settings take their members only.
- **Lists** are written as lists, `allow=[ "Bash", "Read" ]`, or as a constant that holds one. A lone string is not a list.
- **Own tools.** An item of `allow` or `deny` is a tool's name, `"Edit"`, or a rule in Claude's grammar, `"Bash(make *)"`, whose tool is the text before its `(`. afkd splits `allow` itself: each built-in item's tool goes to `--tools` once, however many rules name it, and every item as written to `--allowed-tools`, so `[ "Read", "Bash(make *)" ]` gives the agent Read and a Bash that runs make and nothing else. With no `allow` the agent has every tool of its kind, and `allow=[ ]` gives it no built-in tool and no MCP server. `deny` goes to `--disallowed-tools` as written, and a call it matches is refused whatever `allow` says, so `allow=[ "Bash" ], deny=[ "Bash(glab *)" ]` runs every command but `glab`.
- **`allow` bounds MCP tools too.** An item names an MCP tool by its full name, `"mcp__github__create_pull_request"`, or all of a server's tools by `"mcp__<server>__*"`. A full name bounds that one tool only under a mode that refuses; under `Bypass_Permissions`, which ignores `allow`, it would give its server's every tool, so it is an error there, and `"mcp__<server>__*"` is written instead. An agent with an `allow` is started with `--strict-mcp-config` and only the servers its items name, taken from the configurations claude would otherwise read: the local and user entries of `.claude.json` and the work dir's `.mcp.json`, the nearest winning. A server no item names is never started, in every mode, `Bypass_Permissions` included, and an agent with no `allow` keeps every server claude finds. The procs of `tools=` (§7.6) are never bounded by `allow`. `deny` still wins over `allow`: `deny=[ "mcp__*" ]` takes every MCP tool away, in every mode. A server a claude plugin, a claude.ai connector or a managed configuration sets up is no configuration afkd reads, so an item that names one is the error below.
- **A rule needs a mode that refuses.** An agent runs with nobody to answer a prompt, so a call no `allow` item gives is refused in every permission mode but `Bypass_Permissions`, which runs anything. Under it a rule in `allow` bounds nothing, so the two are an error together. So is an MCP tool's full name, which gives its whole server (the error below). A built-in tool's name, `"mcp__<server>__*"`, a bare `"mcp__<server>"` and anything in `deny` are not.
- **A bare name in `deny` takes the tool away**, so one whose tool `allow` also gives, by name or by a rule, is an error. A rule in `deny` takes a part of a tool and is never one.
- **Rules are claude's.** A plugin kind whose manifest declares `allow` or `deny` takes tool names in them, and a rule is an error. `allowed_tools` and `disallowed_tools` are no parameters of an agent, and `tools` takes procs (§7.6): given a list of strings, each is refused with the list written into `allow` or `deny`.
- **Skills** are relative paths, each resolved first hit wins through three tiers: the service's `<work_dir>/.afkd/skills/`, the config directory's `skills/`, and an installed plugin's skills under its install name (`@local/inbox/triage`). `afk lint` reports a name no installed plugin provides (`unknown-skill`), and `afk doctor` looks in the first two tiers as well.
- **Permissions are not the boundary.** `allow` and `deny` shape what the agent intends; the jail it runs in bounds what it can reach (§8.2). `Bypass_Permissions` widens nothing about a jail.

```afk
import "ai:claude"

GIT_WRITES :: ["Bash(git push *)", "Bash(git reset *)"]

critic :: agent(claude) {
  timeout         30m
  model           "sonnet"
  effort          Medium
  permission_mode Plan
  skills          "@local/inbox/triage"
  allow           "Read", "Grep", "Bash(cargo test *)", "Bash(git diff *)"
  deny            GIT_WRITES
}
```

**Errors**

- `claude.agent has no parameter "<name>"`. Hint: `did you mean "model"?`, or `its parameters are …` when nothing is near. A parameter of the other compiled-in kind gets the note `allow is a parameter of claude.agent`, hint `remove it, or call claude.agent(…)`. For a plugin kind the hint lists its parameters, as in `its parameters are timeout, skills, session and tier`.
- `unknown setting "<name>" for agent(claude)`, for a block agent's line its kind does not take. Hint: `did you mean "model"?`, or `its settings are …` when nothing is near. A setting of the other compiled-in kind gets the note `allow is a setting of agent(claude)`. `allowed_tools "Read"` and `disallowed_tools "Read"` hint `write allow "Read"` and `write deny "Read"`, and a block's `tools "Read", "Grep"` is `an agent's own tools go in allow` with the hint `write allow "Read", "Grep"`.
- `an agent's own tools go in allow`, for `tools` given a list of strings on a claude agent, or on a plugin kind whose manifest declares `allow`. Hint: `write allow=[ "Read", "Grep" ]`, the list as written, or `[ … ]` for one over several lines. Any other value is §7.6's.
- `claude.agent has no parameter "allowed_tools"`, given a list of strings. Hint: `write allow=[ "Bash(git *)" ]`. `disallowed_tools` the same, hint `write deny=[ "Bash(rm *)" ]`.
- `agent '<name>': allow names MCP server "<server>", which no MCP configuration sets up`, when an agent with an `mcp__` item in `allow` is started and no configuration sets up the server the item names, as in `"mcp__jira__*"` with no `jira`. The call fails, naming the server, and claude is not started. A configuration file that is not valid JSON fails the start too, naming the file. The files are read only when `allow` holds an `mcp__` item.
- `under Bypass_Permissions the rule "Bash(make *)" refuses nothing`, at each rule in `allow`. Hint: `drop permission_mode=Bypass_Permissions, write "Bash" alone, or put what is refused in deny`.
- `under Bypass_Permissions the MCP tool "mcp__github__create_pull_request" gives every tool of its server`, at each item of `allow` that is an MCP tool's full name. Hint: `write "mcp__github__*", or drop permission_mode=Bypass_Permissions`. `"mcp__<server>__*"`, a bare `"mcp__<server>"` and every item of `deny` are no error.
- `deny takes away Bash, which allow gives`, at the name in `deny`. Hint: `drop "Bash" from allow`, which names each item of `allow` that gives the tool, as in `drop "Bash(make *)" and "Bash(git diff *)" from allow`.
- `echoer.deep_agent takes no rules in allow`, or `in deny`, at a rule given a plugin kind. Hint: `write the tool's name alone: "Bash"`.
- `model is named-only`, for a positional argument a setting takes, as in `claude.agent("sonnet")`. Hint: `pass it by name: model="sonnet"`. One no setting takes, such as `claude.agent([ 1 ])`, is `claude.agent takes 0 positional arguments` (§3.7).
- `missing argument budget of kanban.fast_agent`, for a setting the manifest marks `required`.
- `codex.Effort has no member "Max"`. Hint: `its members are Minimal, Low, Medium, High and Xhigh`, or `did you mean High?`. A `session` or `permission_mode` member names its enum by its members: `enum { Fresh, Per_Item, Shared } has no member "none"`.
- `expected claude.Effort, found codex.Effort`, with the note `parameter effort of claude.agent takes a claude.Effort`.
- `unknown name "Hihg"`, for a word that is no member of the enum an agent's setting takes, `effort=Hihg`. Hint: `did you mean High?`, or `write one of Low, Medium, High, Xhigh or Max`.
- `expected list[str], found str`, for `skills="review"`, with the note `parameter skills of claude.agent takes a list[str]`. Hint: `write [ "review" ]`.
- `timeout must be longer than 0s`. Hint: `write a duration above 0s, such as 30m`.
- `unknown name "opus"`, for an unquoted model, with the note `only an agent's enum setting takes a bare word`. Hint: `a string is quoted: "opus"`.
- Warning: `skill "<name>" is not provided by an installed plugin`, with the note `afk doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/`.
- Warning, for `claude`: `` unrecognized model `<model>` in agent `<agent>` — forwarded to the worker as written ``, at the `model` value. Hint: `` did you mean `<model>`? ``, only for a near model that is not an older generation of the same family. `afk lint` reads it off the loaded agent, as `unknown-model` (§16.4).

### 7.3 Calling an agent

```text
ask  = 'ask' postfix [ '[' type ']' ] '(' expr { ',' identifier '=' expr } [ ',' ] ')'   (§3.7)
```

`ask` is a reserved word (§1.6) that stands only in front of a call to an agent or a session, and binds to that call alone (§3.1). A call that runs an agent for minutes at a cost is marked where it is written, so it reads differently from a proc call that builds a string.

`ask critic(prompt)` runs the agent once on `prompt`, a `str`, and returns a `result[T, claude.Error]`, `result[T, codex.Error]` for codex: `Ok` of its reply, a `T` when the call names it, `ask critic[T](prompt)`, and the final message as a `str` otherwise, or `Err` of why it failed (§7.4). A reply type is written here and nowhere else: an agent and a session take none (§7.1, §2.8).

- **The prompt** is the first argument, passed by position. No prompt, a named one or a prompt of another type is §3.7's argument error, naming the agent as the call writes it.
- **Settings for one call.** After the prompt a call takes the named-only `timeout`, on every kind, and `model`, `effort` and `tools`, on `claude` and `codex`, each typed as its setting is (§7.2): `ask critic(prompt, model="opus", effort=High, timeout=2h)`. Each wins over the agent's setting for that call alone, and the next call uses the setting again, so `tools=[ ]` takes the agent's tools away for one call (§7.6). Every other setting stays the agent's. A call on a session (§7.5) keeps its conversation with them.
- **The reply type of one call.** A `[T]` right after the callee, `ask critic[Report](prompt)`, `ask c.critic[T](prompt)` or `ask chat[T](prompt)`, names the type this call's reply has (§7.4): the CLI is handed `T`'s schema, the reply decodes into it and fails when it does not fit, and the call returns `result[T, claude.Error]`. `T` is any type a reply may be, `str` included: `ask critic[str](prompt)` hands no schema and replies in text. It holds for that call alone, so `ask finder[list[Bad_File]](p)` replies with a list and `ask finder(p)` on the same agent in text, and one proc that takes a plain `claude.Agent` or `claude.Session` asks it for one type at one call and another at the next. A call without brackets replies with text, or a plugin kind's Reply. Only an `ask` takes the brackets, and brackets whose type's head names a value stay an index: `ask crew[i](prompt)` and `ask crew[0](prompt)` read an element of `crew`. A type parameter of the proc around the call is not a reply type here.
- **Known when it runs.** A setting's value may be any expression of its type, a parameter or a local included. One §7.2 refuses is an error where load knows it, as a `timeout` of `0s` written in, and fails the run when the call runs otherwise, as a local agent's does (§7.1).
- The callee is an agent, as a definition or as a parameter, local, loop variable or field of its agent type (`ask c.critic(prompt)`), or a session (§7.5), `ask chat(prompt)`.
- **`ask` and its call.** `ok(ask critic(p)) ?? ""` falls back on the reply, `match ask critic(p) { … }` matches it as a statement or as a value, and `ask c.critic(p).cost` reads the field off the result (§3.1). A callee that is itself a call, or has one in its field or index chain, is written in parentheses, `ask (pick())(prompt)` or `ask (crew().critic)(prompt)`.
- **A call without `ask`** is a load error, `critic is an agent, call it with ask` (`chat is a session, …`), at the callee, and **`ask` before anything else** is `ask takes a call to an agent or a session`: a proc's call, a std function's, an action's, a proc value's or a literal. Either way the call is still bound and typed, so it raises that one error.
- A piped prompt, `prompt |> critic`, is a call without `ask` (§3.8): the error's hint writes `ask critic(prompt)`. `ask` stands in front of a call only, so there is no `prompt |> ask critic`.
- A prompt over several lines is a backtick string inside the parentheses (§1.8). Its closing fence stands alone on its line, so the `)` follows on the next, at the statement's indent, and `afk fmt` prints it so.
- **A call never fails the run by itself** (§4.13). A failed or timed-out agent is an `Err`: read it with `match ask critic(prompt) { Ok(v) => …; Err(e) => fail(e.message) }`, take the reply with a fallback, `ok(ask critic(prompt)) ?? ""`, or drop it on purpose with `_ =`. A call alone as a statement is a warning (§4.2).
- A prompt read from a file is the text `fs.read_file(path)`'s result holds, read with `match` or `ok(…) ??` (§4.13).
- A call runs in its caller's context: the current directory, the `env` overlays and the jail around it (§6.5). The agent starts in that directory.

<!-- validate: steps -->
```afk
match ask builder("Implement task/README.md, try 1 of 3 — 実装して") {
  Ok(_) => {}
  Err(e) => fail("builder: #{e.message}")
}
mut plan := ""
match fs.read_file("#{run.scratch_dir}/plan.md") {
  Ok(text) => plan = text
  Err(err) => fail(err.message)
}
reply := ok(ask critic(``
  Is this plan safe to ship? Answer yes or no, then one line why.

  #{plan}
  ``
)) ?? ""
if reply == "yes" {
  $ echo approved in #{duration.to_str(critic.duration)}
}
match ask critic("Review it again — 再確認", model="opus", effort=High, timeout=2h) {
  Ok(_) => {}
  Err(e) => fail("critic: #{e.message}")
}
_ = ask builder("Summarise what changed for the changelog")
```

**Errors**

- `critic is an agent, call it with ask`, for a call to an agent that stands without `ask`, at the callee: `chat is a session, call it with ask` for a session. Hint: the call written with `ask`, the callee and each argument as written, `name=value` for a setting, a piped first argument in first place and a part over several lines as `…`: `ask critic("Review it", model="opus")`.
- `ask takes a call to an agent or a session`, for `ask` before a call of a proc, a std function, an action, a slot or a value of a proc type, or before anything that is no call. Hint: `drop the ask: format_plan(p)`, or `drop the ask: 3`.
- `` unexpected `<-` ``, for an arrow from a prompt to an agent or a session. Hint: `an agent is asked with its prompt: ask critic("Review it")`, with the agent and the prompt as the source writes them, either one shown as `…` when it runs over several lines (§3.1).
- `missing argument prompt of critic`, for a call with no prompt.
- `prompt is positional`, for `ask critic(prompt="…")`. Hint: `pass it in its place`.
- `expected str, found int`, for a prompt of another type, with the note `parameter prompt of critic takes a str`. Hint: `write "3"`.
- `critic has no parameter "modle"`, for a name the call does not take. Hint: `did you mean "model"?`, or `its parameters are prompt, timeout, model, effort and tools` when nothing is near, as for `allow` or `skills`. For an agent of a plugin kind the hint is `its parameters are prompt and timeout`, and `effort` gets the note `effort is a setting of claude and codex`.
- `model is named-only`, for a second positional argument of a setting's type, as in `ask critic("a", "b")`. Hint: `pass it by name: model="b"`, or `timeout=5m` for `ask critic("a", 5m)`. One no setting takes, `ask critic("a", [ 1 ])`, is `critic takes 1 positional argument`, with the hint `its named-only parameters are timeout, model, effort and tools, and none takes a list[int]` (§3.7).
- `codex.Effort has no member "Max"`. Hint: `its members are Minimal, Low, Medium, High and Xhigh` (§7.2).
- `expected claude.Effort, found codex.Effort`, with the note `parameter effort of critic takes a claude.Effort`.
- `writer takes no tools`, for `tools` at a call to an agent of a plugin kind (§7.6).
- `only a claude or codex agent declares its reply type`, at the brackets of `ask writer[int](p)` on an agent of a plugin kind, for any type, `str` too, with the note `an agent of a plugin's worker kind replies with text`. Hint: `drop the brackets: ask writer(…)`. A type that is not JSON data is §7.4's `a reply is JSON data, not a duration`, at the brackets.
- `timeout must be longer than 0s`, for a `timeout` of `0s` or below known at load. Hint: `write a duration above 0s, such as 30m`.
- Fails the run, for a `timeout` known only when the call runs: `timeout must be longer than 0s`.
- `local "notes" is not callable`, for a value that is neither an agent nor a session, with §3.7's note. For a `T?`, `cannot call maybe, a claude.Session?, which may be nil`, with the check-or-fallback hint of §2.6.
- `the result[str, claude.Error] that ask critic(…) returns is never used` (§4.2), a load error.
- `result[str, claude.Error] has no field "value"`, for a reply read as a field, as in `ask critic("x").value`. Hint: `read the value with match: match ask critic("x") { Ok(v) => …; Err(e) => … }, or drop the error where it shows: ok(ask critic("x")) ?? …`. `error`, `session` and `ok` take the hint `read the error with match: …`, and `cost`, `turns` and `duration` §7.4's (§2.13).
- `a constant must be known at load: a call is not` (§5.2).

### 7.4 Results and spend

A call returns a result of its agent kind (§2.13): `result[T, claude.Error]` for a claude agent, `result[T, codex.Error]` for codex, with `T` the call's `[T]` (§7.3), else `str`. A plugin's worker kind returns `result[echoer.Reply, echoer.Error]` when its manifest declares reply fields, `echoer.Deep_Reply` for its kind `deep`, and `result[str, echoer.Error]` when it declares none. The type is known at load from the call that made the agent, so a call through a parameter, a local or a loop variable has it too.

- **`Ok`** holds the reply: the call's `[T]`, else the final message as a `str`. A plugin kind's reply type holds `value`, the plugin's answer as a `str`, and the fields its manifest's `[[kind.reply]]` tables declare, each of its declared type and at its zero when the plugin did not report it. Reading any other field is an error.
- **`Err`** holds the kind's error (§2.9), whose `message` says why the call failed: `timed out after 20m`, `stopped at its turn limit`, a reply that does not fit its type (below), `could not launch claude: ` and the system's reason for a CLI the system would not start, or `no reply: ` and the reason the agent's CLI gave, `no reply` alone when it gave none.
- A result is read with `match`, `ok(…) ??`, `result.is_ok` or `result.is_err` (§14.26) and has no fields (§2.13): a call's `value`, `error`, `session` and `ok` are errors whose hints write the `match`. A plugin kind's reply is an ordinary value (§2.8): stored, passed, returned, and copied like every value. Its fields are read-only, and it never compares.

**Spend.** An agent and a session carry what their calls have spent this run, read as fields:

| Field | Kinds | Type | Holds |
| --- | --- | --- | --- |
| `cost` | `claude` | `float` | the US dollars claude reported for its calls; `0.0` when it reported none |
| `turns` | `claude`, `codex` | `int` | the agent's turns over its calls |
| `duration` | every kind | `duration` | the wall time its calls took |

- An agent's fields sum every call made under its identity (§7.1) in this run: calls to it, calls with settings of their own (§7.3), and calls on its sessions. A session's sum only the calls on its conversation, through any copy of the handle (§7.5).
- A failed call counts as well: the time it took, and whatever usage the agent reported before it failed, as for a reply that does not fit.
- Before the first call each reads `0.0`, `0` and `0s`. A run is one run of a slot or a script's `main`, with the procs and `parallel` branches it calls; a tracker's hooks each start from `0` (§11.9).
- Reading a field the kind lacks is an error that names the fields it has. Reading one is a use of the agent, as a call is (§7.5).
- A run's outcome carries neither cost nor turns (§11.9).

<!-- validate: decl -->
```afk
review :: proc(a: claude.Agent, diff: str) -> float {
  match ask a("Review this diff — 差分を確認して:\n#{diff}") {
    Ok(said) => $ echo #{said}
    Err(e) => fail("#{e.message} after #{int.to_str(a.turns)} turns")
  }
  a.cost
}

second_opinion :: proc(a: codex.Agent, diff: str) -> bool {
  (ok(ask a("Is this diff correct? Answer yes or no.\n#{diff}")) ?? "") == "yes"
}
```

#### A typed reply

A call that names a type in brackets, `ask finder[T](…)`, replies with a `T`. afkd hands the agent's CLI a JSON schema of the type and decodes the reply into it, so code reads the answer's fields instead of picking them out of text. `///` lines above a struct, an enum or a field (§1.2) tell the agent what it means.

<!-- validate: decl -->
```afk
/// How bad it is: Low for style, High for a bug.
Level :: enum { Low, High }

/// A file the review found invalid.
Bad_File :: struct {
  /// The file's path, from the repo root.
  path: str,
  /// Why it is invalid, in one sentence.
  reason: str,
  level: Level,
  /// How many invalid lines each author wrote, by name.
  lines: map[str, int],
}

finder :: agent(claude) { model "sonnet" }

audit :: proc() -> int {
  match ask finder[list[Bad_File]]("Find every invalid file in the dir — 無効なファイル") {
    Ok(files) => {
      for bad in files {
        $ echo #{bad.path} #{str.from_enum(bad.level)}: #{bad.reason} #{int.to_str(bad.lines["日本"] ?? 0)}
      }
      len(files)
    }
    Err(e) => fail("finder: #{e.message}")
  }
}
```

- **The type** is JSON data: `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them, nested to any depth, recursive structs included. Only a `claude` or `codex` agent declares one; a plugin kind's agent replies with text.
- **The schema.** Its root is an object holding the type under `value`. A struct lists every field as required and allows no other, an enum is a string of its members, and a `T?` is its type or `null`. An enum with a member that carries values (§2.4) is an `anyOf` on its `$defs` entry: the members that carry nothing as one `{"type": "string", "enum": [...]}` case, then each member that carries values as an object of that one key, required and nothing else allowed. A member of one value holds that value's schema, `{"Running": 2}`, and one of several an object keyed by position, `"0"`, `"1"` and on, every key required, `{"Failed": {"0": "clippy is red", "1": 101}}`. claude takes it as `--json-schema`. codex takes it as an `--output-schema` file in its strict form, where a `map` is a list of `{key, value}` pairs that afkd folds back into a map.
- **Descriptions.** A described struct, enum or field has its text as `"description"` on the struct's `$defs` entry, on the enum's schema and on the field's property: `"path": {"type": "string", "description": "The file's path, from the repo root."}`. A field whose type is a struct keeps its own beside the `$ref`, and one around an optional, a list or a map sits on that, outside its type's. A member that carries values has its text on its case, and the described members that carry nothing have theirs as `name: text` lines, one each, on the string case, or on a plain enum's schema after its own text and a blank line. A field whose type is a described enum, as `level` above, has the two in one text, the field's first and a blank line between, or the enum's alone when the field has none. A place written as a described type alias (§2.14), the reply type itself, a field's type, a list's or map's item or a type under `?`, has the alias's text there too, after the field's and before the enum's, a blank line between each: with `/// Who signs off.` above `Signer :: str`, `signer: Signer` is `{"type": "string", "description": "Who signs off."}`. Both forms carry them: codex's strict form takes a `"description"` everywhere the open form has one.
- **The value** is the `Ok`'s `T`, read with `match` or `ok(…) ??`. A reply decodes into the member it names: `"Approve"` into `Approve`, `{"Change": ["rename x"]}` into `Change(["rename x"])`.
- **A reply that does not fit** is a failed call. The reply is decoded whole or not at all: an answer in text instead of the type, text that is not JSON, a value of the wrong JSON type, a missing or `null` field that is not a `T?`, an extra key, an `int` with a fraction, a word that is not a member of the enum and an object that names no member that carries values each give an `Err`, whose `message` names where, as a `json.Error` does (§14.10). A missing or `null` field of a `T?` type is `nil`. The call's cost, turns and time still count to its agent's fields, and its node in the run tree is failed.

A call names its reply type itself with a `[T]` after the callee, `ask finder[list[Bad_File]](…)` (§7.3), the one place a reply type is written: an agent or a session takes none. Claude takes a new schema on each turn of a resumed conversation, so a session's turns each name their own (§7.5):

<!-- validate: decl -->
```afk
Bad_File :: struct {
  /// The file's path, from the repo root.
  path: str,
  /// Why it is invalid, in one sentence.
  reason: str,
}

finder :: agent(claude) { model "sonnet" }

audit :: proc() -> int {
  match ask finder[list[Bad_File]]("Find every invalid file in the dir — 無効なファイル") {
    Ok(files) => {
      for bad in files {
        $ echo #{bad.path}: #{bad.reason}
      }
      len(files)
    }
    Err(e) => fail("finder: #{e.message}")
  }
}
```

A reply of an enum whose members carry values names one member, and a `match` reads what it carries. `reviewer` below is handed `{"anyOf": [{"type": "string", "enum": ["Approve"]}, {"type": "object", "properties": {"Change": {"type": "array", "items": {"type": "string"}}}, "required": ["Change"], "additionalProperties": false, "description": "It goes in once these change, one line each."}, …], "description": "What the reviewer decided."}` as `Verdict`'s `$defs` entry, and replies `"Approve"`, `{"Change": ["rename x"]}` or `{"Reject": "it breaks the build"}`:

<!-- validate: decl -->
```afk
/// What the reviewer decided.
Verdict :: enum {
  Approve,
  /// It goes in once these change, one line each.
  Change(list[str]),
  /// It can never go in, and why.
  Reject(str),
}

reviewer :: agent(claude) { model "sonnet" }

review :: proc(diff: str) {
  verdict := ok(ask reviewer[Verdict]("Review this diff — 差分:\n#{diff}")) ?? fail("no verdict")
  match verdict {
    Approve => $ gh pr merge --squash
    Change(items) => {
      for item in items {
        io.println("change: #{item}")
      }
    }
    Reject(why) => fail("rejected: #{why}")
  }
}
```

**Errors**

- `a reply is JSON data, not a duration`, or `a reply is JSON data, and Bad_File.when is a duration` for a struct's field, and `… and Build.Waited is a duration` or `… and Build.Failed.1 is a duration` for a member's value, by its place's key when the member carries several. Hint: `declare it as str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- `only a claude or codex agent declares its reply type`, at the brackets of a call on an agent of a plugin kind, with the note `an agent of a plugin's worker kind replies with text`. Hint: `drop the brackets: ask writer(…)`.
- `an agent takes no reply type`, for the `-> T` of an agent block and the brackets of `claude.agent[T](…)` (§7.1), and `claude.Agent takes no reply type` for `claude.Agent[T]` and `claude.Session[T]` written as a type (§2.8). A proc that takes an agent writes the plain `claude.Agent`, and each call it makes names its own type.
- `expected result[str, claude.Error], found result[list[Bad_File], claude.Error]`, for a call that names its reply type where a text one is wanted.

A reply that does not fit is no load error. Its `Err`'s `message` reads:

- `the agent answered in text instead of list[Bad_File]: "Here are the invalid files: src/日本.rs"`, for a run that ended with prose instead of a reply in the type, quoting what it said, cut to 200 characters;
- `the reply is invalid JSON: EOF while parsing a list at line 1 column 11`, for a reply that opens as JSON and breaks off;
- `the reply does not fit list[Bad_File]: value[1].reason is missing, not a string`, and `… value[0].lines["日本"] is 1.5, not an int`, for a value of the wrong type;
- `the reply does not fit list[Bad_File]: value[0].size is not a field of Bad_File`, for an extra key;
- `the reply does not fit list[Bad_File]: value[0].level is "huge", not one of "Low", "High"`, for a word the enum lacks;
- `the reply does not fit Verdict: value is "Merge", not "Approve", or an object keyed by "Change" or "Reject"`, for a word no member that carries nothing has, in an enum with members that carry values; `value.Merge is not a member of Verdict that carries values; those are "Change" and "Reject"`, for an object of a key that names none; and `value holds 2 keys, not one member of Verdict`, for an object of more keys or none;
- `the agent gave up fitting its reply to list[Bad_File]`, for a claude run that ran out of its own retries to fit the schema.

**Errors**

- `result[str, claude.Error] has no field "cost"`, for spend read off a call's result. Hint: `read cost off the agent, which sums its sends this run: <agent>.cost`, and the same for `turns` and `duration`.
- `codex.Agent has no field "cost"`, and `codex.Session has no field "cost"`. Hint: `its fields are turns and duration`. On a plugin's agent, `echoer.Agent has no field "turns"`, hint `its only field is duration`. `did you mean "cost"?` for a near name.
- `echoer.Reply has no field "<field>"`, for a field the plugin's manifest does not declare. Hint: `did you mean "words"?`, or `its fields are value and words`.
- `unknown type "claude.Reply"` (§2.8), and `plugin echoer has no handle type "Deep_Reply"` for a kind that declares no reply fields (§2.10).
- `expected claude.Agent, found codex.Agent`, for an agent of another kind (§2.8).
- `fields of echoer.Reply are read-only` (§2.8).

### 7.5 Sessions

The `session` setting says which conversation a call to the agent continues:

| `session` | A call to the agent |
| --- | --- |
| `Fresh` | starts a new conversation, every time |
| `Per_Item` | continues the conversation of the claimed item the run works on, resumed whenever that item comes back |
| `Shared` | continues one conversation of this agent in this service, kept under the key `shared` |

- Conversations are always scoped by the service and the agent, so two services, or two agents of one service, never share one.
- `Per_Item` is valid only where every service that calls the agent, directly or through procs, has a trigger that claims work (§11.9). A script claims nothing, so an agent its `main` reaches, directly or through procs, takes no `Per_Item` (§18.1). Making a session with the agent, as in `claude.session(coder)`, is not a use either rule counts, since a call on the session continues the session's own conversation. A call to the agent, or the agent passed to a proc, still is.

**Session values.** Code that picks which calls share a conversation makes one with a call, its kind's package's `session`, as `claude.agent` names the call that makes an agent:

- `claude.session(agent: claude.Agent, ~key: str? = nil) -> claude.Session`, and `codex.session(agent: codex.Agent, ~key: str? = nil) -> codex.Session`. The session takes no reply type: each turn's reply is its call's `[T]`, or text without one.
- **No key** makes a new conversation that lasts as long as the run. Nothing else can name it.
- **A key** resumes the conversation stored under it for this service and agent, or starts it when there is none, and it carries across runs. The key is the `session` setting's key space: `claude.session(coder, key=card.key)` is what `Per_Item` does, with the key written. `key` is named-only, so `claude.session(coder, "notes")` is §3.7's argument error. An empty key fails the run.
- **A local agent** (§7.1) keeps no conversation across runs, so a session made on one takes no key; with none it is a conversation that lasts the run, as any keyless session is.
- **Calling.** `ask chat(prompt)` is a call to the session's agent, with its reply type, timeout, argument and failure rules (§7.3), that continues the session's conversation whatever the agent's `session` setting. It takes the settings a call sets for itself too, `ask chat(prompt, effort=High)`, and keeps the conversation with them. A call to the agent itself stays governed by the setting. A turn's `[T]` (§7.3), `ask chat[Report](prompt)`, holds for that turn only: the conversation goes on, and the next turn names another type, or none and replies with text.
- **A handle.** A session is passed, returned, and stored in locals, lists, maps and struct fields; a copy names the same conversation (§2.12). Its fields are its kind's spend, summed over the calls on its conversation this run (§7.4), and it does not interpolate. `==` is true when two name the same conversation, so two `claude.session(coder)` are never equal.
- **Turns.** Within a run, calls on one conversation run one at a time, whichever handle each goes through, in the order they start. A `parallel` branch cancelled while it waits its turn ends without calling the agent.
- **Plugin kinds** have no sessions: `<leaf>.session(…)` on a plugin with worker kinds is an error, and a manifest may not name an action `session` (§13.5).

```afk
import "ai:claude"

import "@acme/kanban"

coder :: agent(claude) {
  model   "opus"
  session Per_Item
}

develop :: service(kanban) {
  board     "Engineering — エンジニアリング"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run, card) {
    match ask coder("Plan #{card.title}") {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }

    chat := claude.session(coder)
    _ = ask chat("Read task/README.md and list the risks")
    review(chat)

    memory := claude.session(coder, key="#{card.key}/review")
    _ = ask memory("The reviewer asked for changes: apply them")
  }
}

review :: proc(chat: claude.Session) {
  match ask chat("Now write the tests for those risks") {
    Ok(_) => {}
    Err(e) => fail(e.message)
  }
}
```

The call to `coder` continues the card's own conversation, `chat` one that ends with the run, and `memory` one that the card's next run resumes.


**Errors**

- `session=Per_Item needs a trigger that claims work`, at the argument, with the note `agent "groomer" is used by service "nightly" (daemon.afk:6), and service(daily) claims nothing`. Hint: `drop session=Per_Item, or use the agent only under a claiming trigger`.
- `session=Per_Item needs a trigger that claims work`, at the argument, for an agent a script's `main` reaches, with the note `agent "coder" is used by the script's main (kiwi.afk:9), and a script claims nothing`. Hint: `write session=Shared, or make a session with claude.session(…)`, or `write session=Shared` for a plugin kind.
- `enum { Fresh, Per_Item, Shared } has no member "none"`. Hint: `its members are Fresh, Per_Item and Shared` (§7.2).
- `expected claude.Agent, found codex.Agent`, with the note `parameter agent of claude.session takes a claude.Agent`.
- `expected str?, found int`, with the note `parameter key of claude.session takes a str?`.
- `key is named-only`, for a key passed by position. Hint: `pass it by name: key="notes"` (§3.7).
- `a local agent cannot keep a conversation`, at the key of a session made on a local agent, as in `claude.session(writer, key="notes")`. Hint: `declare it with ::, as in writer :: agent(claude) { model model }`, the block with the local's settings as written, and no `session` line added (§7.1).
- `std package claude has no value "session_open"`, at the callee as the file names the package. Hint, the call to `session` with its key named: `write claude.session(coder, key="notes")`, with `…` for a value over several lines.
- `plugin echoer has no sessions`, with the note `its worker kind echoer declares no session support`. Hint: `call the agent itself: <agent>(prompt), which its session setting governs`.
- `claude.session is a function`. Hint: `call it: claude.session(…)`.
- `cannot interpolate a claude.Session`. Hint: `#{…} takes a str`.
- Warning: `the claude.Session that claude.session returns is never used`. Hint: `use it, as in a condition or an assignment, or drop it with _ = claude.session(…)`.
- Fails the run: `claude.session: the key is empty`.

### 7.6 Procs as tools

```text
tools_arg = 'tools' '=' expr
tool      = proc_name | 'fn' '.' 'partial' '(' proc_name { ',' named_arg } ')'   (§6.6)
```

`expr` is any expression of a list of procs: a list written in place, `'[' [ tool { ',' tool } [ ',' ] ] ']'`, a local, a parameter, a field, a constant or a call's result.

An agent calls the procs it is given: `tools` hands a claude or codex agent a list of procs, and the agent decides when to call one, with the arguments it picks, and reads what it returns. The config's own code does the work, typed as every other call is.

```afk
import "ai:claude"
import "std:io"
import "svc:manual"

Check :: struct { name: str, ok: bool, log: str }

/// Runs one make target and says whether it passed, with its output.
///
/// Parameters:
///   name : The make target, such as lint or test.
///
/// Returns whether it passed, and what it printed.
run_check :: proc(name: str) -> Check {
  match exec(["make", name], timeout=10m) {
    Ok(r) => Check{ name, ok: true, log: "#{r.stdout}#{r.stderr}" }
    Err(e) => Check{ name, ok: false, log: "#{e.stdout}#{e.stderr}" }
  }
}

fixer :: agent(claude) {
  model "opus"
  allow "Read", "Edit"
  tools run_check
}

fix_ci :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask fixer("Make every check in the Makefile pass, and say what you changed.") {
      Ok(changes) => io.println(changes)
      Err(e) => fail("no fix: #{e.message}")
    }
  }
}
```

- **What it takes.** `tools` is any expression of a list of procs, in a call and in an agent's definition: a list written in place, a local, a parameter, a field such as `project.tools`, a constant or a call's result. So a config lets each project name its own tools, as `tools=project.tools` below does. A proc value carries its tool wherever it goes, through locals, parameters, fields, lists, maps and returns, so a tool's name, description and parameters are its proc's declaration's, however the list was made. In a list written in place each item is a proc named directly, as `run_check`, `deploy.ship` or a local proc in scope (§5.4), an `fn.partial` of one (§6.6), or a name that holds one: a constant, top-level, a local definition or a package's (§5.2), or a local nothing assigns again after it is declared (§4.3, §4.4), whose value is such a proc, `fn.partial` or name. With `add_one := fn.partial(add, x=1)`, `tools=[ add_one ]` is the tool `tools=[ fn.partial(add, x=1) ]` is. Any other item of a proc type in a list written in place, a parameter, a loop variable, a name a `match` arm binds, a local assigned again, a field or a list or map item read off one of them, or a call's result, holds a proc the load does not know, and so does a list given as a value. A proc with a named-only parameter is taken as any proc value is (§6.4). A claude or codex agent takes it, declared or local, and so does a call to one, whose list takes the place of the agent's for that call (§7.3). `tools=[ ]` gives no tools, and at a call takes the agent's away. An agent of a plugin's kind takes no procs, but a manifest that declares a setting `tools` keeps it: there `tools` is that setting, of the manifest's type, as any other it declares (§7.2).
- **A tool's name** is its proc's, as declared: `run_check`, and `ship` for `deploy.ship`. Two tools of one name in one list are an error.
- **Its description** is the proc's summary (§1.2), then, for a proc that returns a value, a blank line and its `Returns` paragraph as it is written. The summary and the paragraph keep their line breaks, and no other paragraph is part of it.
- **Its input** is a JSON object of the proc's parameters, in order, but those an `fn.partial` sets: each a property named after its parameter, of its type's JSON schema as a typed reply's struct field is written (§7.4), described by its item's text of the `Parameters:` block, wrapped lines joined by single spaces, and joined with a described type's own as a field's is. A positional parameter is required even when it has a default: only a named-only one with a default is optional, and when the agent leaves it out it takes its default. No other property is allowed.
- **Its result** is the proc's value, written as `json.encode` writes it (§14.10). A proc that returns nothing answers with nothing.
- **A tool is described.** A proc in `tools` has a summary, an item of its `Parameters:` block for each parameter the agent sets and a `Returns` paragraph when it returns a value, and each of those parameters and its return type is JSON data, as a reply's type is (§7.4): `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them. A proc that returns several values has no JSON form. A parameter an `fn.partial` sets needs neither an item for the tool nor a JSON form, though the `proc-description` lint (§16.4) asks for one, so `fn.partial(comment, card=card)` hands the agent a tool of `text` alone, whatever type `card` has.
- **No `mut` parameter.** The agent calls a tool with values it picks and holds no variable of its own for the tool to change, so a proc with a `mut` parameter (§6.2) is no tool: `a tool's proc takes no mut parameter, and push has xs`. Hint: `drop the mut, and return what the proc changes`. A local that a call passes `mut` (§3.7) is assigned again, so a name that holds a proc is followed no further and its proc is found as the run goes.
- **Naming a proc there is no call.** The agent decides whether to call it, so naming it in `tools` is neither a call of the proc nor a use of it as a value in the call graph (§6.3). A tool may make an agent with itself among its tools, and a tool's call counts toward §6.3's depth limit on from the calls open where the agent was called.
- **When it is known.** A declared agent's tools are known at load: each proc, and each `fn.partial`'s values, which are load-time values (§6.6), a list given as a value among them, `tools KIT`, once every proc is built. A local agent's and a call's are evaluated as the call runs, each `fn.partial`'s values copied then. An `fn.partial` a name holds bound its values when its constant or local was set, so they are the values copied then. A tracker service's agent declared with `::` keeps its session across calls, so the claimed item's tools go at the call: `ask creator(prompt, tools=[ fn.partial(comment, card=card) ])`.
- **What the load checks.** Each item of a list written in place whose proc the load knows gets every check below, and a list written in place keeps each of them, so nothing checked now is checked later. Any other item of a proc type, and every list given as a value, is checked by its type alone: a list of procs whose parameters and returns are JSON data. Which proc it holds, and whether it is a tool, is found as the run goes.

```afk
import "ai:claude"
import "std:fn"

import "@acme/kanban"

/// Posts a comment on the card.
///
/// Parameters:
///   card : The card to comment on.
///   text : The comment, in markdown.
comment :: proc(card: kanban.Card, text: str) {
  match kanban.comment(card, text) {
    Ok() => {}
    Err(err) => fail("kanban.comment: #{err.message}")
  }
}

creator :: agent(claude) {
  model   "sonnet"
  session Per_Item
}

groom :: service(kanban) {
  board     "Engineering — エンジニアリング"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run, card) {
    _ = ask creator(
      "Groom «#{card.title}», and comment what is missing.",
      tools=[fn.partial(comment, card=card)],
    )
  }
}
```

A project's own tools go in a struct the config passes on, and `tools=project.tools` hands the agent each of them as a tool of its own name, description and parameters:

```afk
import "ai:claude"
import "std:fn"
import "std:io"
import "svc:manual"

Build_Run :: struct { target: str, ok: bool }

Project :: struct { name: str, tools: list[proc(worktree_dir: str) -> Build_Run] }

/// Builds the project in a worktree.
///
/// Parameters:
///   worktree_dir : The worktree to build in.
///
/// Returns how the build went.
build :: proc(worktree_dir: str) -> Build_Run {
  Build_Run{ target: worktree_dir, ok: true }
}

/// Lints the project in a worktree.
///
/// Parameters:
///   target       : What to lint.
///   _worktree_dir : The worktree to lint in.
///
/// Returns how the lint went.
lint :: proc(target: str, _worktree_dir: str) -> Build_Run {
  Build_Run{ target, ok: true }
}

WEB :: Project {
  name  "web — ウェブ"
  tools build, fn.partial(lint, target="style")
}

coder :: agent(claude) {
  model "opus"
}

implement :: proc(chat: claude.Session, p: str, project: Project) {
  match ask chat(p, tools=project.tools) {
    Ok(changes) => io.println(changes)
    Err(e) => fail("no change: #{e.message}")
  }
}

fix :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    implement(claude.session(coder), "Fix the failing build.", WEB)
  }
}
```

At run time:

- **A proc that is no tool fails the call.** A proc the load did not look into is looked up as the call is made, by the proc value and the parameters it has bound, and one that falls short fails the call with the words the load has for it: `tool undescribed has no /// description`, `a tool's proc takes no type parameters, and id has T`, `a tool's proc takes no mut parameter, and push has xs`, `tools takes procs, and int.to_str is a std function`, `tools takes procs by name, and fn.compose(title, size) is a proc(x: int) -> int value`, or `tools holds two tools named scale`. A declared agent's list that falls short is a load error with the same words.
- **The process that runs the agent serves its tools.** The daemon serves a service's, and a script run with `afk FILE` serves its own, with no daemon. Each call to an agent with tools opens a tool server of its own, which lives as long as the call, so two scripts, two services or two agents running at once never reach each other's procs. The agent's CLI reaches it as an MCP server named `afkd`, through `afkd tool-proxy` (see [the CLI](../cli.md)), so `run_check` is `mcp__afkd__run_check` to the agent.
- **It reaches the agent in its jail.** The server is a socket in a private directory, not a port, and a confined agent is given that directory and the afkd binary, so an agent in a `network []` jail (§8) still calls its tools.
- **Without a prompt.** The agent may call every tool without asking, whatever its `allow` and `permission_mode` say. `deny` still wins, in every mode (§7.2).
- **A tool call runs as the caller's code.** The proc runs in the context of the call that sent to the agent, as §6.5 says: the same work dir, env and jail, inside the same `with` scopes. Its node is under the agent's in the run tree. It may call an agent of its own, so an agent can start a subagent.
- **A failing tool answers with why.** A proc that fails, whether by `fail`, a fault or a timeout of its own, such as a command's `timeout` it fails on, answers the agent with the failure's message, `<file>:<line>: <message>`, as a tool error, and the agent's call goes on. The run does not fail by it.
- **A long tool call says what it is doing.** Every 10 s while a tool call runs, afkd tells the agent's CLI what it waits on or runs, such as `waits on queue build` or `runs make test`, the command's first line, as MCP progress. A CLI gives up on a call it hears nothing from, so a long build, or one waiting its turn on a queue, is not abandoned.
- **A cancelled tool call stops.** When the agent's CLI cancels a tool call, afkd stops it as the agent's timeout would: its processes are terminated, a queue it waits on is left without its command running, and a place it holds is given back. The cancelled call is not answered.
- **The agent's timeout bounds its tools.** When the agent's call ends, for any reason, the tool calls still running are stopped and their processes terminated before the send returns. A tool that sends to the conversation calling it (§7.5) waits until that call's timeout ends it.

**Errors**

- `tools is a list of procs, and 5 is an int`, for a value that is no list of procs. Hint: `write tools=[ run_check, … ]`; for one proc, `tools is a list of procs, and check is a proc(name: str) -> bool`, with the hint `write tools=[ check ]`.
- `an agent's own tools go in allow`, for a list of strings on a claude agent, reported once at `tools`, or at each string among procs. Hint: `write allow=[ "Read", "Grep" ]` (§7.2).
- `tools takes procs, and 7 is an int`, for an item that is no proc, a string on codex or at a call among them, `tools takes procs, and int.to_str is a std function`, and `tools takes procs, and to_text holds int.to_str, a std function` for a name that holds one. Hint: `name a proc, as in tools=[ run_check ], or fn.partial(…) one`.
- `tools takes procs by name, and check is a proc(x: int) -> int value`, for an item of a list written in place whose chain ends at an `fn.compose(…)`, which no one declaration gives: `fn.compose(title, size)` itself, or a name that holds it. Hint: `name the proc in the list, or fn.partial(…) it there: a tool's name and description come from its declaration`.
- `a tool of project.tools takes pause, a duration, which has no JSON form`, and `a tool of step returns Row, and Row.when is a duration, which has no JSON form`, for an item of a proc type the load does not know, or a list given as a value, whose proc type takes or returns what is no JSON data. Hint: `a tool's parameters are JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them`, and for a return `a tool returns JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- `tools holds two tools named run_check`. Hint: `a tool is known by its proc's name: keep one`.
- `tool run_check has no /// description`. Hint: `describe it in /// lines directly above run_check :: proc(…)`.
- `tool run_check has no Parameters item for name`. Hint: `add ///   name : <what it is> under /// Parameters: above run_check`.
- `tool run_check returns Check and has no Returns paragraph`. Hint: `end the /// lines above run_check with /// Returns <what it gives>.`
- `tool consult takes critic, a claude.Agent, which has no JSON form`, and `tool file_row takes row, and Row.when is a duration, which has no JSON form`. Hint: `a tool's parameters are JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them; fn.partial(consult, critic=critic) sets it for the agent`.
- `tool helper returns a claude.Agent, which has no JSON form`, and `tool split returns (str, str), which has no JSON form`. Hint: `a tool returns JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- Each `tool …` error of a name that holds the proc is at the name, with the note `add_one holds add, declared here (daemon.afk:7)`.
- `scribe.deep_agent takes no tools`, for an agent of a plugin kind whose manifest declares no setting `tools`, and `writer takes no tools` for a call to one, with the note `only a claude or codex agent calls procs as tools`. Hint: `drop tools, or make the agent with claude.agent(…) or codex.agent(…)`, or for a block, `agent(scribe.deep) takes no tools` with the hint `drop tools, or declare the agent as agent(claude) or agent(codex)`.

## 8. Jails

### 8.1 Declaring a jail

```text
jail_decl = identifier '::' 'jail' [ body ]
```

A jail is a named confinement policy for the commands and agents that run inside it: a process with its own view of the files, the network and the environment, enforced by the operating system (Bubblewrap on Linux).

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `network` | `list[str]` of `name:port` entries | `[ ]` | what the jail may connect to and listen on; nothing else is reached |
| `read_only` | `list[str]` of absolute paths | `[ ]` | bound read-only |
| `read_write` | `list[str]` of absolute paths | `[ ]` | bound read-write |
| `env` | `list[str]` of environment variable names | `[ ]` | the daemon's environment variables its commands and agents get; they get no other |
| `memory` | a size string, such as `"8G"` | 80 % of afkd's own memory limit, or of the machine's RAM | a ceiling on each command and agent |
| `swap` | a size string, such as `"1G"` | 80 % of afkd's own swap limit, or of the machine's swap | a ceiling on each command and agent |

- A jail sets at least one of `network`, `read_only` and `read_write`. `env`, `memory` and `swap` alone do not count: a jail denies the filesystem and the network by default.
- Every path is absolute.
- A size is a whole number with an optional `K`, `M`, `G` or `T`, uppercase and counted in 1024s, so `"8G"` is 8 GiB. Bare digits are bytes. `swap "0"` allows no swap at all.
- Each command and agent a confined step starts runs in a systemd scope of its own, under its jail's ceiling. One over its ceiling has its largest process OOM-killed, never the daemon or another run, and its step ends as a killed command does. The run's log says `out of memory: killed at its 64M memory ceiling`.
- A command or agent with no ceiling of its own, outside any jail too, gets the default.
- A host where afkd cannot make scopes runs every step uncapped, except that a step whose jail sets a ceiling is refused, and so is every file, worktree, `net`, tool-server and remote-daemon call of a block in that jail, which starts no process of its own and so reads the daemon's own environment, home and host where it reads them at all. afkd says why at start and on `afk doctor`'s `memory` row. [Running under a service manager](../cli.md#running-under-a-service-manager) lists when runs go uncapped.
- The run's scratch directory is bound read-write in every jail, so it is never listed. The bind does not count as naming a path: a jail that lists no `read_only` or `read_write` path of its own names none (§8.2).
- A jail binds the current directory (§17.3) only as its paths grant it: read-write, read-only, or not at all. A confined step whose jail does not grant it still starts there, but sees only the paths the jail grants under it, nothing when it grants none, and cannot write in it. The copy of a `with git.worktree(…)` is bound read-write, with its read-only carve-outs, whatever the jail lists.
- For a jailed body the daemon starts a plugin's children under that jail and, whatever the jail lists, binds for them the plugin's state directory, read-write, and its executable, read-only: a child for one action call, a scope's child and a plugin worker (§13.5). So a jail need not name afkd's plugin folder. Nothing else of that folder is bound, and a plugin that reads files beside its executable needs the folder in `read_only`. The jail's own process sees neither, and nothing else of afkd's state is added.
- A `read_write` path at or under `/dev` is bound as a device, and a `read_only` one as a plain file.
- A jail is a value of type `afkd.Jail` (§2.8). Its name is `lower_snake`, and it may be declared in a block of code as a local definition (§5.4).
- **Descriptions.** `///` lines directly above a jail, top-level or local, are its description (§1.2).

The network:

- **An entry is `name:port`.** The name is a host name (`"github.com:443"`), `*` for every name (`"*:443"`), `*.` before a name for every name with one or more labels in front of it (`"*.crates.io:443"` reaches `index.crates.io`, not `crates.io`), an IP address (`"192.0.2.10:22"`, an IPv6 one in brackets), or `localhost`, the machine's own loopback. The port is a number, 1 to 65535. `localhost:*` alone takes every port.
- **Nothing else is reached.** A jail reaches only what its list names. `network [ ]`, and a jail that sets no network, reach nothing, the machine's localhost included: nothing in it connects or listens.
- **The machine's own network.** A jail has no network of its own, so its `localhost` is the machine's. A `localhost:<port>` entry lets it connect to that port, such as the machine's Postgres at `"localhost:5432"`, and listen on it, so a server it starts there is reached from the machine. It listens on the loopback only, never on `0.0.0.0` or another address. Only a `localhost` entry, or one that writes the `.localhost` name asked for (`"api.localhost:8080"`, `"*.localhost:8080"`), reaches the loopback; `*` never does, by any name.
- **Names go through afkd's proxy.** A name is reached at that name and port and never at any other address on that port. afkd starts a proxy outside the jail, which checks the name each connection asks for and resolves it itself, and gives the jail its address in `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` and their lowercase forms, with `NO_PROXY` naming the loopback. A tool that reads them reaches a listed name; one that does not, and connects to an address of its own, is refused. The jail has no DNS of its own. `git` reaches a listed `github.com:22` through `GIT_SSH_COMMAND`, which afkd sets unless the step sets its own, and plain `ssh` to a name with `-o ProxyCommand="afkd jail-connect %h %p"`. An IP-address entry is reached at that address directly.
- **No UDP.** Only TCP leaves a jail.
- **A refusal is named.** A connection the list does not name is refused at once, and the step's stderr says so, as in `afkd: jail refused github.com:443, which its network list does not name`.
- **What it needs.** A jail needs Linux 6.12 or later, for Landlock; one with a list also needs seccomp notifications and pidfds, which that kernel has. Where they are missing, a confined step fails closed and says what is missing.

The environment:

- **Only the names it lists.** A command or agent inside a jail gets none of the daemon's environment variables but the ones its `env` lists, each with the daemon's value. A jail with no `env`, or with `env [ ]`, passes none of them, not even `HOME` or `PATH`. A listed name the daemon does not have stays unset.
- **What the config sets is added.** The service's `env` setting, afkd's `AFKD_SCRATCH_DIR` and `AFKD_INSTANCE`, each `env.vars(…)` around the step and an `sh` call's own `env` reach it whatever `env` lists (§17.4), and so do the variables afkd sets for the step itself: a network list's proxy variables, above, and an agent's own, such as codex's `CODEX_HOME`. Where one of them sets a name `env` lists, its value wins over the daemon's. A plugin the daemon starts for a `jailed` block is the exception for an `env.vars(…)` inside the block (§8.2).
- **Names, not values.** A jail's `env` lists names, `env "HOME", "PATH"`, and passes the daemon's values. A service's `env {}` is a map that sets values, `env { GH_TOKEN: TOKEN }`. A map written in a jail is a type error.
- **What an agent needs.** afkd starts an agent's command-line tool by name, and the tool keeps its login and settings under the home directory, so a jail that confines an agent lists `PATH` and `HOME`, and the variable its credential is in when it logs in with one, such as `CLAUDE_CODE_OAUTH_TOKEN` or `ANTHROPIC_API_KEY`. The same holds for a command that reads its tools' caches from the home directory, as `cargo` and `npm` do.
- **The shell's own search path.** A `$` line whose jail passes no `PATH` still finds a program in `/usr/bin` and `/bin`, through the shell's built-in default, which is the shell's and not the daemon's.
- An entry is a variable's name, letters, digits and `_`, not starting with a digit, written as a string.

```afk
REPO :: "/srv/afkd"

repo_jail :: jail {
  network    "api.anthropic.com:443", "github.com:22", "*.crates.io:443", "localhost:5432"
  read_write REPO, "/srv/キャッシュ"
  read_only  "/usr/", "/etc/ssl/", "/etc/resolv.conf"
  env        "HOME", "PATH", "ANTHROPIC_API_KEY"
}

offline :: jail {
  network []
}

gpu :: jail {
  read_write "/dev/dri/renderD128"
}

build_jail :: jail {
  network    []
  read_write REPO
  read_only  "/usr/", "/etc/"
  memory     "8G"
  swap       "1G"
}
```

**Errors**

- `jail "<name>" sets none of network, read_only and read_write`. Hint: `set at least one of them`.
- `read_only takes an absolute path, not "./相対"`, and the same for `read_write`. Hint: `start it with /; a relative path, "." included, is an error here`.
- `network has no value "host"`, with the note `network takes a list of name:port entries`. Hint: `list the names and ports it reaches, as network [ "github.com:443" ]`. For `loopback` the hint is `list the localhost ports it uses, as network [ "localhost:8080" ]`, and for `off` and `none` it is `nothing to reach is written network []`.
- `unknown name "loopbak"`, with the same note. Hint: `write its entries, as network [ "github.com:443" ]`.
- `"github.com" is not a network entry: the entry has no port`. Hint: `add one, as "github.com:443"`.
- `"github.com:https" is not a network entry: the port is not a number`. Hint: `write it as a number, as "github.com:443"`.
- `"github.com:*" is not a network entry: only localhost takes * as its port`. Hint: `name the port, as "github.com:443"`.
- `"127.0.0.1:5432" is not a network entry: the loopback is written localhost`. Hint: `write "localhost:5432"`.
- `"x:0" is not a network entry: the port must be 1 to 65535`.
- `"git hub.com:443" is not a network entry: the name is not a host name`. Hint: `write a name such as "github.com:443"`.
- `"GH-TOKEN" is not an environment variable name`, for an entry of `env`, with the note `a name is letters, digits and _, not starting with a digit`. Hint: `write "GH_TOKEN"`. For `"$HOME"` and `"${HOME}"` the hint is `write "HOME"`, since an entry names the variable rather than reading it, and for an entry with no letter or digit, such as `""`, it is `write a name, as "HOME"`.
- `expected list[str], found map[str, str]`, with the note `setting "env" takes a list[str]`, for a service's map form, `env { HOME: "/home/you" }`, written in a jail.
- `memory takes a size such as "8G", not "8 GB"`, and the same for `swap`. Hint: `write a whole number and one of K, M, G or T, counted in 1024s`.
- `memory must be more than 0`. Hint: `a step with no memory cannot start; leave memory out for the default`.
- Warning: `the run's scratch dir is bound automatically`, for a listed `run.scratch_dir`. Hint: `remove it: every jail binds the run's scratch dir read-write`.

### 8.2 Applying a jail

```text
jailed_stmt = 'jailed' jail_name block
jail_name   = identifier [ '.' identifier ]
```

- **To a service.** The setting `jail repo_jail` confines every slot of the service (§10.2): `on_start`, `on_stop`, `on_run`, and a tracker's hooks. It is a `jailed repo_jail` around each slot's code, so each slot runs in the jail's own process, and it meets a `jailed` inside a slot as one `jailed` meets another. A plugin action a slot calls runs in the plugin's own process, which the daemon starts under the jail the slot is in (item 3 below).
- **To a block.** `jailed repo_jail { … }` runs one block inside the jail, and is the one way to confine a block of code. It is a statement, and it is a value where an expression stands (§4.1): the value of its block's last expression, given once the jail is left, as `report := jailed repo_jail { … }` shows below. The name is a declared jail, bare or through its package as `jailed ops.repo_jail { … }`: not a local, not a parameter and not any other expression, so a proc that confines a block names the jail it means.
- **Copies.** The block reads the locals and parameters around it as copies taken when it starts, as a proc written inline does (§6.4), so it changes none of them: not by assigning one, not by passing one as a `mut` argument, `map.delete` and `list.push` included. The new value of one comes back as the block's value: `new_dir := jailed repo_jail { … }`. A local the block declares is its own, and it may change it.
- **No way out.** `return`, `break` and `continue` do not leave a `jailed` block, as they do not leave a `parallel` branch (§4.11): the block ends at its last line. A `for` inside the block takes its own `break` and `continue`, and a proc written inline in it its own `return`. Where `parallel` and `jailed` nest, the inner one decides.
- **Nesting tightens.** Nested jails compose by meet: a connection is made only where every network list names it, the paths are those both bind, each with the lesser access, a variable passes only where every `env` names it, and the memory and swap ceilings are the lower of the two. An inner jail never widens the outer one, and an inner jail that sets no network takes the outer one's, and one that names no path takes the outer one's paths, as one that sets no `env` takes the outer one's names.
- **Into calls.** The confinement reaches every proc called inside it and every agent called, calls on a session included (§6.5).
- **An agent needs a jail.** An agent runs unconfined only when the config says so. A call of an agent or a session, `ask reviewer(…)` or a call on `claude.session(…)`, is refused at load where no jail is in force: a slot of a service with no `jail` setting, and the code it reaches by calling a proc by name, outside every `jailed` block. Write `jail unconfined` (§8.3) on the service, or a `jailed` around the call. A script's `main` is the same (§18.1). A service that runs only `$` lines calls no agent and needs none. Three places are not judged at load: the body of a proc written inline (§6.4), which may be called inside a `jailed` through a proc value; a call through a proc value, which names no proc; and a struct constant's proc field (§5.3), which only a proc value reaches. A call there with no jail in force does not start its agent when it runs, and is an `Err` of the same message, its hint `` `jail unconfined`, or `jailed …` around the call ``. Each call is reported once, noting the first slot of a service, or the script's `main`, that reaches it.
- **Everything in the block runs in the jail.** The block's statements and every std call in them, `fs`, `net`, `os`, `path`, `env` and `time` among them, run inside the jail's own process, so the operating system confines each of them as it confines a command. A jail that cannot be started, for want of a confinement backend on the host, fails the whole block before its first statement runs. Three things reach outside that process, and no others:
  1. A plugin trigger's own actions and scopes go to the trigger child the daemon runs for the service.
  2. A scope for each command or agent the block starts is made by the daemon, and a request can only lower the jail's own ceilings.
  3. Plugin calls, scopes and plugin agents are confined by the jail they start in; the daemon starts them. So a variable that only an `env.vars` inside a `jailed` block sets does not reach a plugin's child the daemon starts, unless the jail's `env` lists its name. One set around the block too, as by the service's `env`, does reach it, with the inner value. The daemon raises that child's jail from outside it, with the child's environment, so a name the code in the jail chose, such as `LD_PRELOAD`, could load that code into a process no jail holds. To give a plugin a variable, list its name in the jail's `env`, set it in the service's `env`, or set it with `env.vars` around the outermost `jailed` block. Otherwise a call or a scope fails the run with the message below, and a plugin agent's call is an `Err`. Under `unconfined` (§8.3) nothing is refused.

  The local `afkd.*` calls (`start`, `stop`, `restart`, `run`, `quit`, `reload` and the lanes' capacities) are the daemon's too, and act on their service as they do outside a jail: a waiting `afkd.stop` returns when `on_stop` is done. A call of a remote daemon is dialled from inside the jail.
- **A process tree per step.** Each confined command runs in its own pid namespace, so its process tree ends with it, and its pids are its own. It also has a hostname of its own, `afkd-jail`, which `hostname` and `uname -n` print in place of the host's; the command cannot change the host's. `os.hostname()` in the block gives `afkd-jail` too, since the block runs in the jail.
- **To a request afkd sends itself.** A `net` call is sent from the jail's process, so the jail confines it as it confines a command. It checks the URL's host and port against every list first, and each redirect before it follows it: where a list does not name them it sends nothing and gives an `Err` of a `net.Http_Error` naming the jail whose list does not (§14.17). Where every list names them it sends from the jail, a name through the jail's proxy and the loopback, where a list names it, direct.
- **afkd inside a jail.** The jail's own process starts the commands, agents and jails of the block under the jail's filter, and a list one of them names narrows the jail's own. An afkd that a step of the jail starts for itself is no such process: it cannot start a jail with a list inside a jail that has one, since the kernel allows one seccomp supervisor per process, and the outer empty network allows afkd no proxy. Such a step fails closed and says which. A jail with an empty network starts anywhere.
- A service whose `work_dir` is not at or under a path its jail binds is a warning: its commands would start in a directory that shows them only the paths the jail grants under it, and refuses their writes.

```afk
import "svc:manual"

repo_jail :: jail {
  network    "static.crates.io:443", "index.crates.io:443"
  read_write "/srv/app"
  read_only  "/usr/", "/etc/ssl/"
  env        "HOME", "PATH"
}

no_network :: jail {
  network []
}

ship :: service(manual) {
  work_dir "/srv/app"
  jail     repo_jail

  on_run proc(_run) {
    $ cargo build --release
    jailed no_network {
      $ cargo test --offline
    }
  }
}
```

Inside the `jailed` block, the tests run with no network, only the paths `repo_jail` binds and only the `HOME` and `PATH` it passes.

A block that gives a value, and reads a local around it:

<!-- validate: steps -->
```afk
dir := "/srv/app"
report := jailed build_jail {
  $ cargo test --manifest-path #{dir}/Cargo.toml
  fs.read_file("#{dir}/target/report.txt") |> ok ?? ""
}
$ echo #{report}
```

**Errors**

- `unknown name "<name>"`, for a jail that is not declared, in a service's `jail` setting and after `jailed`. Hint: `did you mean "work_jail" (daemon.afk:4)?`, or `declare it: work_jail :: jail { … }`.
- `expected afkd.Jail, found afkd.Queue`, with the note `setting "jail" takes an afkd.Jail` for the setting, and `jailed takes a declared jail` for the name after `jailed`.
- `jailed takes a declared jail, not the parameter j`, or `not the local j`, for a name that holds a jail but declares none. Hint: `name the jail, as in jailed work_jail { … }`.
- `dir is a copy the jail took when the block started, and cannot be assigned`, for an assignment or a `mut` argument, `map.delete` and `list.push` included, that changes a local or parameter around the block. Hint: `give the new value back as the block's value, as in new_dir := jailed work_jail { … }`.
- `return cannot leave a jailed block`. Hint: `give the value as the block's last line, as in x := jailed <jail> { … }`. For `break` and `continue` it is `<word> cannot leave a jailed block`, with the hint `the block ends at its last line; skip the rest with if`.
- `the jailed block is used as a value, but its last line gives nothing`, at the block's last statement, or its empty block. Hint: `end it on the value it gives, or on return, break, continue or fail(…)`.
- `` expected a jail's name after `jailed`, found `(` ``, for anything but a name after `jailed`. Hint: `name a declared jail, as in jailed work_jail { … }`.
- Warning: `work_dir "/srv/api" is not under a path the jail binds`, with the note `jail "work_jail" is declared here (daemon.afk:2)`. Hint: `bind work_dir in read_write or read_only, or move it under a bound path`.
- `every slot of service "<name>" runs inside the same jailed <jail>` (§4.12).
- `a constant must be known at load: a jailed block is not`, as for a `with` (§4.1).
- When the block runs: `the environment variable <NAME> is set inside the jail and not listed in the jail's env, so no plugin gets it: list it there, or set it around the jailed block`, led by the plugin and the action or withable, as in `@acme/kanban.note: `, or for a plugin agent by its kind and plugin.
- `an agent runs unconfined only when the config says so`, at the agent's name in a call of an agent or a session that a slot of a service with no `jail` setting reaches, or a script's `main`, with no jail in force. Note: `reached from slot "on_run" of service "site" (daemon.afk:6)`, or `reached from the script's main (daemon.afk:12)`. Hint: `` `jail unconfined`, or `jailed …` around the call ``, and for a script's `main`, `` put `jailed unconfined { … }`, or another jail, around the call ``.

### 8.3 The built-in jail unconfined

`unconfined` is a value of type `afkd.Jail` that no program declares. It stands where a declared jail's name does: a service's `jail` setting, the name after `jailed` (§8.2), a local, an argument and a struct field of type `afkd.Jail`.

- **In place.** `jail unconfined` and `jailed unconfined { … }` run their code where it stands, with no backend, no jail process and no policy. The code sees the host and the daemon's whole environment, as code with no jail does. A `jailed unconfined` block still reads the locals around it as copies and gives its last line as its value (§8.2), and the run tree shows it as a jail node labelled `unconfined`.
- **Inside another jail, that jail holds.** `jailed unconfined` adds no jail and lifts none: in `jailed repo_jail { jailed unconfined { … } }`, and in a `jailed unconfined` of a service whose `jail` is `repo_jail`, the code runs in `repo_jail` as before.
- **No backend.** A service whose only jail is `unconfined` needs no confinement backend, so it starts on a host that has none.
- **No work_dir warning.** The warning for a `work_dir` not under a path the jail binds (§8.2) does not apply, since there is no policy to bind.
- **A service with no `jail` setting** runs its code outside every jail, so an agent it calls must be jailed: write `jail unconfined`, or a `jailed` around the call (§8.2). Unconfined is the choice the config makes, never the default.
- **A taken name.** No declaration, local, parameter, loop variable or binding is named `unconfined` (§12.6). It is not a constant: read where a constant must be known at load, it is not known there, as a declared jail is not.

```afk
import "svc:interval"

probe :: service(interval) {
  every    1h
  work_dir "/srv/リポ"
  jail     unconfined

  on_run proc(_run) {
    $ uname -n
    report := jailed unconfined {
      $ make
      "✓ 日本"
    }
    $ echo #{report}
  }
}
```

**Errors**

- `` `unconfined` is already the built-in jail unconfined ``, for a declaration, a local, a parameter, a loop variable or a binding named `unconfined` (§12.6). Hint: `give it another name`.
- `cannot assign to the built-in jail unconfined`, for an assignment to it. Hint: `declare a local with mut name := … and assign to that`.

## 9. Queues

### 9.1 Declaring a queue

```text
queue_decl = identifier '::' 'queue' [ body ]
```

A queue is a named lane that services take turns on: at most its capacity of their runs run at once.

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `capacity` | `int`, `0` to `32` | `1` | how many runs of the lane's services run at once |

- `name :: queue` declares a lane of capacity 1, and `name :: queue { capacity 3 }` one of capacity 3.
- `capacity 0` declares the lane paused: no run on it starts until code or the CLI gives it capacity (§9.3). It is a warning.
- A queue is a value of type `afkd.Queue` (§2.8). Its name is `lower_snake`, and it is declared at the top level only.
- **Descriptions.** `///` lines directly above a queue are its description (§1.2).

<!-- validate: decl -->
```afk
heavy :: queue { capacity 2 }
light :: queue
gpu :: queue { capacity 1 }
frozen :: queue { capacity 0 }
```

`frozen` loads with the warning below.

**Errors**

- `capacity must be 0 to 32, not 33`.
- `unknown setting "<key>" for queue`. Hint: `its settings are capacity`.
- `unknown setting "slots" for queue`, for a queue's `slots`. Hint: `write capacity`, not the list of its settings.
- Warning: `queue "<name>" is paused at capacity 0`, with the note `every run on it waits until the lane gets capacity`. Hint: `give it capacity, or open it at run time with afkd.set_capacity`.
- `a queue is declared at the top level, not inside a proc or slot` (§5.4).

### 9.2 Joining a queue

- A service joins at most one lane with its `queue` setting, `queue heavy`, or `queue shared.heavy` for a lane of another package (§10.2).
- **Its place.** The setting may call the lane with the place the service takes on it, `queue heavy(priority=High, weight=99)`, or `queue shared.heavy(priority=Low)` across packages. The arguments are the prelude `queue`'s two named-only parameters (§14.2), so a block takes its place the same way (§9.4):
  - `priority=`, an `afkd.Priority`: `Low`, `Normal` or `High`, `Normal` by default.
  - `weight=`, an `int` from 1 to 1000, 1 by default.

  A bare `queue heavy` is `Normal` at weight 1. The call runs nothing: it only names the place, and a lane is called nowhere else.
- **What counts.** Every run of a service on the lane holds one of its places while it runs, and so does every `with queue(…)` block on it (§9.4). `on_start` and `on_stop` never take their service's lane. A run inside `with unqueue(…)` holds no place on that lane for the block (§9.4).
- **Who goes next.** When a place frees, the highest level waiting goes next, always: nothing is preempted, so a `Low` service may wait as long as higher ones keep arriving, and no weight lifts a waiter over a higher level.
- **The share within a level.** Of the waiters at one level, the lane is shared by weight. Each service keeps a pass, how much of the lane it has had: every turn adds 1/weight of a stride to it, and the waiter with the lowest pass goes next, of equal passes the one that arrived first. Two services that both keep waiting, one at weight 99 and one at 1, get the lane 99 times out of 100.
- **No banked turns.** A service that joins the line again after time away is lifted to the pass its level last granted at, so its time away banks no turns. A block on a lane its run already holds takes no turn (§9.4). A beat of a trigger that claims work takes the lane before it polls, and gives its turn back when it claims nothing, so a tracker service that polls often spends its weight on work, not on empty checks.
- **One pending run.** A service has at most one run waiting, so a paused lane holds one run per service, not one per missed trigger.
- A service's instance copies share its lane, its place and its pass: together they spend one service's share (§10.6).

```afk
import "std:int"
import "svc:fswatch"
import "svc:interval"

heavy :: queue { capacity 2 }

builder :: service(fswatch) {
  paths "src"
  queue heavy(priority=High)

  on_run proc(_run, changes) {
    $ ./build.sh #{int.to_str(len(changes))}
  }
}

indexer :: service(interval) {
  every 15m
  queue heavy(priority=Low)

  on_run proc(_run) {
    $ ./reindex.sh --lang ja
  }
}
```

**Errors**

- `priority is an argument of the queue, not a service setting`, at a service's `priority` key. Hint: `write queue heavy(priority=High)`, the service's own `queue` call with the level added after any argument it already passes, `<lane>` for a service on no lane, and `priority=…` for a value that is no level.
- `weight must be 1 to 1000, not 0`, at the value, for a weight known at load. A weight known only at run time fails the run at the `with`: `queue(heavy): weight must be 1 to 1000, not 0`.
- `priority is named-only`, for an argument passed by position. Hint: `pass it by name: priority=High`.
- `heavy has no parameter "colour"`. Hint: `its parameters are priority and weight`.
- `unknown name "Urgent"`, for a `priority=` word that is no member of `afkd.Priority`, a member written bare as every member is (§2.4). Hint: `did you mean "urgent" (daemon.afk:15)?` for a name in scope, or none where no name is near.
- `unknown name "<name>"`, for a lane that is not declared. Hint: `did you mean "lane" (daemon.afk:3)?`, or `declare it: lane :: queue { … }`.
- `expected afkd.Queue, found afkd.Jail`, with the note `setting "queue" takes an afkd.Queue`.
- `queue "heavy" is not callable`, for a lane called in code. Hint: `remove the ( ) to read it: heavy`.

### 9.3 Capacity at run time

`afkd.get_capacity(lane)` reads a lane's capacity as it is now, `afkd.set_capacity(lane, n)` sets it from code, and `afkd.reset_capacity(lane)` restores the declared one, `lane` being the lane's name as a string, `"heavy"`; their signatures are §14.7's. The CLI and the dashboard change it too.

- A capacity set at run time lives in memory only: a restart or a reload restores the declared capacity.
- Raising a lane's capacity starts a waiting run at once. Lowering it never interrupts a run in progress.

<!-- validate: steps -->
```afk
match afkd.set_capacity("heavy", 1) {
  Ok() => {}
  Err(err) => fail("cannot narrow the lane: #{err.message}")
}
$ ./migrate-database.sh --region 東京
_ = afkd.reset_capacity("heavy")
```

**Errors**

- `capacity must be 0 to 32, not 33`, at the argument, for a capacity known at load.

### 9.4 A block on a lane

`with queue(q) { … }` runs one block of a run on one place of lane `q`, so a run that needs the lane for one step, a build or a GPU job, takes it for that step alone and the rest of the run stays off it.

- **Wait, hold, give back.** The block waits for a place on the lane, holds it while it runs, and gives it back when it ends for any reason, as every withable's teardown runs (§4.12): success, `return`, `break`, `continue`, `fail(…)`, a failure, a timeout or a stop.
- **Order.** A waiting block is ordered as a waiting run is (§9.2), in the same line, at its own call's place: `with queue(heavy, priority=High, weight=4)`, `Normal` at weight 1 unless the call says otherwise, whatever place its service's own runs take. Its turns count against its service's pass, as the service's runs do.
- **Capacity.** A block holding a place counts against the lane's capacity as a run does. A paused lane holds the block, and a capacity set by `afkd.set_capacity`, the CLI or the dashboard lets it in (§9.3).
- **A lane the run holds.** A block on a lane the run already holds, through its service's `queue` or an enclosing `with queue(…)`, goes straight through and takes no second place, so a lane of capacity 1 never waits on itself. The `parallel` branches inside such a block hold it too. `on_start` and `on_stop` hold no lane, so a block in them waits for its place.
- **The wait is part of the run.** The run has started when its block waits, so the wait counts in the run's time, in `afk runs` and the dashboard alike, and it has no bound of its own. A stop or a drain (`afk stop`, a restart, a reload, a graceful quit) leaves the run to finish, so the block goes on waiting for its place, however long it takes, and runs when it has it. Only an abandon (`afk stop --abandon`) or another cancel of the run ends the wait: the run ends stopped at the `with`, not failed, and the block does not run. `afk runs` lists it `stopped`, no `on_fail` runs and no attempt is counted, and a tracker gives the claim back (§17.6). A block whose lane is free runs after a stop, as every other statement does (§17.6).
- **What shows the wait.** While a block waits, `afk top` shows its service `Queued`, with `waiting on <lane>` on its info page, `afk status` shows it `queued` on the lane, `afk runs` lists the run's outcome as `waiting on <lane>`, and the run tree holds a `⏳` node for the wait beside the block's `🚦` node (§17.7).
- **Two lanes.** Two runs that take two lanes in opposite orders can each wait for the other's place for ever. Take lanes in one order everywhere.

```afk
import "svc:daily"

heavy :: queue { capacity 2 }

nightly :: service(daily) {
  at "03:00"

  on_run proc(_run) {
    $ ./fetch.sh
    with queue(heavy) {
      $ ./build.sh --target "x86_64 — 夜間"
    }
    $ ./report.sh
  }
}
```

`./fetch.sh` and `./report.sh` run off the lane; only `./build.sh` waits for, and takes, one of `heavy`'s two places.

**Giving a place back**

`with unqueue(q) { … }` gives the run's place on lane `q` back for one block, and takes it again after, so a run that waits a long time on something that needs none of its places on the lane lets the next run in line go meanwhile.

- **What it gives back.** The one place the run holds on `q` where the block stands, whether its service's (§9.2) or an enclosing `with queue(…)` block's, also when the `unqueue` is in a proc the block calls, directly or through others. The next waiter on the lane goes.
- **The retake.** When the block ends, by its end, a `return`, a `break` or a fault caught around it, the run waits for the place again, ordered as the place was first taken: a service's at its service's place and pass, a block's at its own call's place (§9.2). The run goes on once it holds it again. Two places given back by nested `unqueue` blocks are taken back as each block ends, innermost first. If the block failed, its fault stands.
- **The wait.** The wait for the place again is a lane wait as above: a `⏳` node in the run tree, inside the `unqueue` node, `queued` on the lane in `afk status` and `afk top`. A drain during it waits for the place; an abandon during it fails the run with `stopped while waiting on queue <lane>`.
- **Inside the block.** The run holds no place on the lane, so a `with queue(…)` on the same lane there waits for a place of its own.
- **Scripts.** A script has no lanes, so there the block only runs.

```afk
import "ai:claude"
import "svc:manual"

agents :: queue { capacity 1 }
builds :: queue { capacity 2 }

/// Builds the release binary, once the builds' lane has a place for it.
build :: proc() {
  // Give back the place on agents until the build is done.
  with unqueue(agents) {
    with queue(builds) {
      $ cargo build --release
    }
  }
}

implementer :: agent(claude) {
  model "opus"
  tools build
}

implement :: service(manual) {
  queue agents

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    match ask implementer("Make the change, and build it with the tool — 完了したら教えて") {
      Ok(_) => $ ./report.sh "完了 ✓"
      Err(e) => fail("no change: #{e.message}")
    }
  }
}
```

The run holds its place on the agents' lane while its agent works, and the agent's tool call waits for and runs on the builds' lane, which needs none of the agents' place, so another run of the agents' lane goes meanwhile. The tool call runs on the run's own place: the retake after the block waits until the run holds the place again, even if the agent ends or the CLI cancels the call meanwhile, and only a cancel of the run itself cuts it. `./report.sh` runs once the place on `agents` is held again.

**Errors**

- `expected afkd.Queue, found afkd.Jail`, with the note `parameter q of queue takes an afkd.Queue`.
- `unqueue(<lane>): the run holds no place on it`, the run's fault when it holds no place on the lane where the `unqueue` stands.
- `unqueue(<lane>): the other branches run on this place`, the run's fault when the `unqueue` is in a `parallel` branch of a place the run held outside the `parallel`, since the other branches still run on it.
- `an afkd.Scope is valid only directly after with` (§4.12), for a withable called anywhere else, as for a config's own proc's call (§5.1).
- `every run of service "<name>" runs inside queue(<lane>)`, at the service's name (§4.12). Hint: `write queue <lane> on the service, which puts every run on the lane`.
- `stopped while waiting on queue <lane>`, the fault text when a cancel, as an abandon sends, ends the wait: of a run that ends stopped when the wait is a block's own, of a run that fails when it is the retake after an `unqueue`.

## 10. Services

### 10.1 Declaring a service

```text
service_decl = identifier '::' 'service' '(' qualified_name ')' body
```

A service is a supervised unit of work: one trigger kind, named in its header, decides when it runs, and its slots hold the code that runs.

- `name :: service(kind) { … }`. The kind is a trigger kind: a compiled-in one under the name its import binds, or a plugin's (§11.1).
- The body holds the trigger kind's settings, the service settings every service has (§10.2) and its slots (§10.3), all flat in one block. `on_run` is required.
- By convention, not enforced, the body lists the trigger's settings first, then a blank line and the service settings, then the slots. `afk fmt` sets each slot apart with one blank line.
- A service is declared at the top level only, and its name is `lower_snake`. Its identity is `pkg.name`, or the plain name in package main: the name the CLI, the dashboard, its run directories and its worktree branches use (§12.7).
- A service is a value of type `afkd.Service` (§10.7).
- **Descriptions.** `///` lines directly above a service are its description (§1.2). It is separate from the `description` setting (§10.2), which is what the dashboard shows.

```afk
import "std:fs"
import "svc:daily"

REPO :: "/srv/afkd"

repo_jail :: jail {
  network    "localhost:*"
  read_write REPO
}

heavy :: queue { capacity 2 }

nightly :: service(daily) {
  at       "02:30"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  work_dir    REPO
  jail        repo_jail
  queue       heavy
  autostart   false
  description "Builds and tests the workspace every weeknight — 毎晩"
  env         { LOG_LEVEL: "info", RUST_BACKTRACE: "1" }

  on_start proc() {
    match fs.make_dir("cache/tmp", parents=true) {
      Ok() => {}
      Err(err) => fail(err.message)
    }
  }

  on_run proc(_run) {
    $ cargo test --workspace
  }

  on_stop proc() {
    _ = fs.remove_dir("cache/tmp", recursive=true, force=true)
  }
}
```

**Errors**

- `` expected `(` and the service kind, as in `service(interval)`, found `{` `` (§5.1).
- `unknown service kind "<kind>"`. Hint: `did you mean "manual"?`, or `compiled-in service kinds are interval, daily, hourly, monthly, fswatch, webhook and manual; a plugin adds its kinds where it is imported`. A kind's import missing is §11.1's error.
- `missing required setting "on_run" for service(<kind>)`. Hint: `add on_run proc(run) { … }`, with the kind's parameters.
- `a service is declared at the top level, not inside a proc or slot`. Hint: `move "nightly" to the top level of the file: the daemon finds services, queues and the daemon block only there`.
- `unknown setting "<key>" for service(<kind>)`. Hint: `did you mean "day"?`, or a list of the service's and the kind's keys.
- `service "<name>" is not lower_snake` (§1.5).

### 10.2 Service settings

Every service has these keys, whatever its trigger kind. No trigger kind declares one of them.

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `on_run` | slot | required | once per run, passed what its kind passes (§10.3) |
| `on_start` | slot | empty | once when the service starts; passed nothing |
| `on_stop` | slot | empty | once when it stops; passed nothing |
| `work_dir` | `str`, an absolute path | afkd's working directory | where each run starts; a relative path is an error, `"."` included |
| `jail` | a jail | none: an agent needs one | confines every slot (§8.2) |
| `queue` | a queue, or a call of one, `heavy(priority=High, weight=99)` | no lane | the lane the service's runs take turns on, and their place among its waiting runs (§9.2) |
| `env` | `map[str, str]` | `{ }` | environment variables for the commands and agents of every slot; each key a name of letters, digits and `_`, not starting with a digit |
| `autostart` | `bool` | `true` | `false` boots the service stopped, waiting to be started |
| `keep_runs` | `Always` or `On_Fail` | `On_Fail` | which run directories are kept (§10.5) |
| `stop_on_fail` | `bool` | `false` | `true` stops the service after its first faulted run |
| `instances` | `n(N)`, `each(LIST)` or `on({"<pattern>": n(N) or each(LIST), …})`, N an `int` and `LIST` a `list[str]`, each from 1 to 10 | `n(1)` | a pool of up to N copies of the service, or a copy per string of a list, in the configuration or on each machine a pattern matches (§10.6) |
| `description` | `str` | none | what the service is for: 1 to 200 characters, no control characters |

- Every other key of the body belongs to the trigger kind (§11.1). An unknown key is an error whose did-you-mean looks at both sets.
- `env` is the service's layer of the environment its commands and agents get, over the daemon's own and under any `env.vars(…)` (§4.12). Inside a jail the daemon's own is only the variables the jail's `env` lists, and the service's `env` reaches a confined step whatever that list names (§8.1). `env.get(…)` in code reads the environment of the process the code runs in: the daemon's, and inside a jail the jail's, which holds the daemon's variables its `env` lists and the ones afkd sets for the jail itself (§14.5); it never sees the service's `env`.
- `autostart false` keeps the service stopped at boot, and when a reload adds it: a service a reload adds starts as its `autostart` says. Changing it on a service already loaded starts or stops nothing.
- `stop_on_fail true` lets the faulted run finish, its `on_fail proc(run, outcome)` run (§10.3) and then `on_stop` run, then stops the service as `afkd.stop(self)` would. A faulted `on_start` stops the service in any case.
- `description` is cosmetic: changing it and reloading repaints the dashboard without a restart.

**Errors**

- `work_dir takes an absolute path, not "."`. Hint: `start it with /; a relative path, "." included, is an error here`.
- `priority is an argument of the queue, not a service setting` (§9.2).
- `"GH-TOKEN" is not an environment variable name` (§5.3).
- `n takes 1 to 10 copies, not 11`, and `instances takes n(N), each(LIST) or on({"<pattern>": n(N), ...})` (§10.6).
- `keep_runs has no value "never"`, with the note `keep_runs takes Always or On_Fail`. Hint: `write one of its words, such as keep_runs Always`.
- `description is empty`. Hint: `describe the service, or drop the setting`.
- `description is 202 characters long, over the 200 allowed`.
- `description holds the control character \t`. Hint: `remove it: a description is one line of text`.
- `autostart takes a value, not a { … } block` (§5.3).
- The jail and queue errors are §8.2's and §9.2's.

### 10.3 Slots

A slot is a setting whose value is a proc: `proc`, a parameter list and a block, written after the slot's key as `on_run proc(run) { … }`, or the name of a proc, `on_run build`. A service's slots have two owners:

- **The base service** owns `on_start proc()` and `on_stop proc()`, the same in every service. They are passed nothing, since they are not part of any run. It also owns `on_fail proc(run, outcome)`, which every service may write, passed the run that faulted and its outcome (§2.8): it runs once after every run that faults, in that run's own directory, so `run.id` and `run.scratch_dir` are the failed run's, and `outcome.error` is the run's fault and `outcome.duration` how long the run took. A trigger kind that declares an `on_fail` of its own, as a tracker's is, replaces it.
- **The trigger kind** owns everything about runs: which run slots it has, `on_run` always and a plugin's hooks, and what each is passed (§11.1, §11.9).

The rules:

- **A proc always.** Every slot is a setting whose value is a proc. One written in place is `on_start proc() { … }`, its parameter list always written. A slot written without `proc`, `on_run(run) { … }`, or without its parentheses is an error, and `afk fmt` leaves such a file as it is.
- **Every parameter, its type left to the kind.** A slot names every parameter its kind passes, in the kind's order. The names are free and `_` skips one, so a slot still names every parameter, and one it does not read is written `_name`, as `on_run proc(_run)`: the `unused-parameter` warning (§16.4) asks for it. A parameter's type may be left out, and is then the one the kind passes there: `on_run proc(run, changes)` is checked exactly as `run: afkd.Run, changes: list[str]` written out would be, and its body gets the same errors. A type that is written must be the kind's, and a head may mix the two. A missing or extra parameter, or a written type other than the kind's, is an error whose hint writes the head, each parameter's name without its type. Only a slot written in place takes its types from its place: a declared proc writes every parameter's type (§6.2).
- **A proc by its name.** A slot may name a proc instead, its package's own or an imported one: `on_run build`, `on_claim deploy.claim`. The proc's type (§2.7) must fit the slot's signature: the same parameter types in order and the same return, the names free. The proc is the slot's code. It runs as the slot written in place with its body would, in the service's jail, env and work_dir, and its `return` ends the slot. The call graph has an edge from the slot to the proc (§6.3), and a reload sees an edit to the proc's body as an edit to every service that names it. A `~` parameter is part of a proc's type, so a proc with one, even with a default, is no slot's code, and neither is a proc with a `mut` parameter, which the type marks (§2.7).
- **No `mut` parameter.** The daemon passes a slot copies, and no caller holds a variable for the slot to change, so a slot's parameter takes no `mut`, written in place. To change what it is passed, copy it into a local, `mut copy := card`, and change that.
- **The run first.** `on_run`, and each hook that runs after the run, is passed the run first, an `afkd.Run`: `run.id` is the run directory's name, which `afk runs` lists, and `run.scratch_dir` the run's scratch directory. `run.machine` is the machine's name in the organization it joined on app.afkd.sh, or its hostname while it has joined none. `run.service` is the service as `afk trace` takes it before the slash, its run directory's segment: `lunchbox.develop.1` for a copy, `develop/builder.0` in a joined configuration. `run.instance` is the copy's string, a `str`, as `$AFKD_INSTANCE` holds it: the copy's string under `each(LIST)`, its index under `n(N)`, and `"0"` for a service that is not copied. So `afk trace <service>/<id>`, written from the two, finds the run. There is no ambient run: code that needs run data takes it from this parameter, and a proc takes it as an argument.
- **No run before the run.** A hook that runs before the run, such as a tracker's `on_claim`, is passed the claimed item and no run, since none exists yet. `on_start`, `on_stop` and such a hook have no run, so calling a proc that takes an `afkd.Run` from them, or naming one as their code, is an error.
- **Commands see the run too.** Every command a run slot starts has `$AFKD_SCRATCH_DIR` in its environment, and every jail binds that directory (§8.1).
- **Nothing calls a slot.** A slot returns no value, and `return` ends it early (§4.8). Nothing calls a slot.

<!-- validate: steps -->
```afk
report := "#{run.scratch_dir}/report — 報告.md"
match fs.write_file(report, "run #{run.id}\n") {
  Ok() => {}
  Err(err) => fail(err.message)
}
$ ./summarise.sh "$AFKD_SCRATCH_DIR"
```

Two services that run the same steps name one proc:

```afk
import "afkd"
import "svc:manual"

/// Builds the release and runs the tests.
///
/// Parameters:
///   _run : The run being built.
build :: proc(_run: afkd.Run) {
  $ cargo build --release
  $ cargo test --offline
}

ship :: service(manual) {
  work_dir "/srv/app"
  on_run   build
}

ship_staging :: service(manual) {
  work_dir "/srv/app-staging"
  on_run   build
}
```

An `fswatch` service's `on_run` written with the wrong type:

```text
daemon.afk:7:29: error: parameter "changes" of on_run is list[str] under service(fswatch), not list[int]
  on_run proc(run, changes: list[int]) {
                            ^^^^^^^^^
  hint: write on_run proc(run, changes)
```

**Errors**

- `slot "<slot>" needs proc before its parameters`, for `on_run(run) { … }`. Hint: `write on_run proc(run) { … }`, the parameters as written.
- `slot "<slot>" needs parentheses after proc`, for `on_start proc { … }`. Hint: `write its parameters after proc, as in on_start proc(…) { … }`.
- `slot "<slot>" needs proc and its parameters`, for a bare block, `on_run { … }`. Hint: `write on_run proc(run) { … }`, or `write on_start proc() { … }`.
- `<slot> is a code slot`, for a value that is not a proc's name where a slot goes, such as a string. Hint: `write on_run proc(run) { statements }`.
- `<slot> under service(<kind>) is <type>, found <type>`, for a proc of another type named in a slot, as in `on_run under service(manual) is proc(run: afkd.Run), found proc(run: afkd.Run, dry: bool)`, with the note `wrong is declared here (daemon.afk:10)`, or `found proc(run: afkd.Run, ~via: str = _)` for one with a `~` parameter. Hint: `write on_run proc(run)`, the head.
- `parameter "<name>" of <slot> is <type> under service(<kind>), not <type>`, for a written type other than the kind's. Hint: `write on_run proc(run)`, the head.
- `<slot> under service(<kind>) is missing parameter "card"`, or `parameters "card" and "outcome"`. Hint: the head, as in `write on_done proc(run, card, outcome)`.
- `too many parameters: on_run under service(manual) gives (run: afkd.Run)`. Hint: `write on_run proc(run)`. For a base slot it is `too many parameters: on_start gives none`, with the note `on_start and on_stop are not part of a run`, hint `write on_start proc()`.
- `on_claim under service(kanban) takes no run: it runs before any run exists`. Hint: `write on_claim proc(card)`.
- `proc "<name>" takes an afkd.Run, and on_start has no run`, for a proc called or named in `on_start`, with the note `on_start, on_stop and a hook run before the run, such as on_claim, are not part of any run (reference §10.3)`. Hint: `call it from a run slot, such as on_run`.
- `unknown name "run"`, in a slot that has no `run` parameter. Hint: `there is no run namespace: run data is a run slot's first parameter, as in on_run proc(run) { … }, and a proc takes it as run: afkd.Run`.
- `a slot returns no value` (§4.8).
- `a slot's parameter takes no mut`, for `on_run proc(mut run, card)`. The `mut` is read past. Hint: `copy it into a local with mut copy := run, and change that`.
- `` `<name>` is not mut ``, for a change to a slot's parameter. Hint: `copy it into a local with mut copy := <name>, and change that`, and for a `mut` argument, `pass that`.
- `unknown setting "on_tick" for service(interval)`, for a slot the kind does not have (§10.1).

### 10.4 Lifecycle

- **`on_start proc()`** runs once when the service starts: at boot, when it is started, and on a restart. If it faults, no run happens, `on_stop proc()` still runs, and the service stops.
- **`on_run proc(…)`** runs once per run. Runs of one service never overlap: a trigger event that arrives during a run coalesces into one pending run.
- **`on_fail proc(run, outcome)`** runs once after each run that faults, whatever the fault: a `fail(…)`, a runtime error, or the fixed 10-minute bound of a `$` line (§17.6). It never runs after a run that ends well or is parked, nor after an `on_start` that faults. It runs in the failed run's own directory, in the service's jail, `env` and `work_dir`, before `on_stop` when `stop_on_fail` stops the service. A fault in it is logged once, as its own, and never runs it again.
- **`on_stop proc()`** runs once when the service stops, whatever stops it: a stop, a restart, a quit, `stop_on_fail` after a faulted run, or a faulted `on_start`. It does not run after each run, so it is written to tolerate an `on_start` that never finished.
- **Ending a slot.** A bare `return` ends a slot early with success, and `fail(…)` ends it with a fault (§4.9).
- **Commands that never return.** A stop waits for the running step, so a foreground command that never returns holds the stop until its timeout ends it, 10 minutes unless its `sh(…)` or `exec(…)` call sets another. A long-running process starts in `on_start proc()` with `sh(…, detached=true)`, which returns once the process is spawned and fails the run only if it cannot be, and is stopped in `on_stop proc()`.
- How a quit, a stop and a restart drain a run in flight is §17.6's.

```afk
import "std:fs"
import "std:time"
import "svc:interval"

preview :: service(interval) {
  every 5m

  work_dir "/srv/app"

  on_start proc() {
    serve := "echo $$ > .preview.pid; exec ./serve --port 5173"
    if Err(e) := sh(serve, detached=true, capture=false) {
      fail("command failed: #{serve} (#{e.message})")
    }
    time.sleep(2s)
  }

  on_run proc(_run) {
    match sh("curl -fsS http://localhost:5173/", timeout=10s) {
      Ok(_) => {}
      Err(_) => fail("the preview server stopped answering — 応答なし")
    }
  }

  on_stop proc() {
    $ kill -- -$(cat .preview.pid)
    _ = fs.remove_file(".preview.pid", force=true)
  }
}
```

### 10.5 Kept runs

Each run has a directory, `runs/<identity>/<run id>/`, holding its log, its trace and its scratch directory. `keep_runs` says which are kept:

|  | `Always` | `On_Fail` (the default) |
| --- | --- | --- |
| while the run runs | `runs/<identity>/<run id>/` | `$TMPDIR/afkd/runs/<identity>/<run id>/` |
| after a success | kept | deleted |
| after a fault or a park | kept | moved to `runs/<identity>/<run id>/` |

Under a tracker trigger each attempt is a run of its own, so an item that fails once and then succeeds keeps the failed attempt and drops the clean one.

`afk runs`, `afk trace` and the run tree `afk top` fills in when it attaches read a run in flight from `$TMPDIR/afkd/runs/` as well as the kept runs, so under the default they show a service's failures and the runs it has in flight. A remote `afk runs` or `afk top` reads the daemon's own `$TMPDIR`. A local one reads its own, so run it with the daemon's.

### 10.6 Instances

`instances` takes one of three forms, each written bare, as a word is (§5.2). An `n(N)` count is the ceiling of an elastic pool: the service starts with one copy, starts the next whenever none is idle, and stops an idle copy after 10 minutes while another is idle, never going past its N. N is an `int` from 1 to 10 known at load, a constant included. An `each(LIST)` is no pool: it is one fixed copy per string of its list. A service with no `instances` is `n(1)`.

- **`n(N)`** runs a pool of up to N copies in the whole configuration.
- **`each(LIST)`** runs one copy per string of `LIST`, a `list[str]` known at load, `map.keys(ACCOUNTS)` of a constant map included, with 1 to 10 strings. An element may stand more than once, and each time it does is a copy of its own with the same `run.instance`, so `each(["a", "a", "b"])` is two copies on `"a"` and one on `"b"`. `instances` gives the strings no meaning of its own: the config reads them, such as to pick the account a copy runs on.
- **`on({"<pattern>": n(N) or each(LIST), …})`** runs on each machine a pattern matches, a pool of up to N copies for an `n(N)` or every copy of the list for an `each(LIST)`, and none on a machine no pattern matches. The two may be mixed in one map. The argument is one map literal from a string to `n(N)` or `each(LIST)`, with at least one entry. A pattern is a machine's name in which `*` stands for any run of characters, as `"alpha-7941"`, `"delta-*"` and `"*"`, and it is not empty. Case counts. Where several patterns match a machine, the one with the most characters other than `*` wins, and the first written wins a tie.
- **Names.** A pool's copies are named `develop.0` upwards: `selfdev.develop.0` and so on in another package. A service whose N is 1 keeps its plain name, so raising `n(1)` to `n(2)` renames the service to `develop.0`. The copies of an `each` are named `.0` upwards by their place in the list, and a list of one string keeps the service's plain name. A service of `on` is named `develop.0` when the largest of its counts, or of its lists' lengths, is above 1, and has its plain name otherwise, whichever machine it lands on. Each copy has `AFKD_INSTANCE` in its commands' environment, its index under `n(N)` and its string under `each(LIST)`, and no count: a pool resizes, so a `hash % COUNT` shard cannot be sound over it. `run.instance` (§10.3) is the same value, a `str`.
- **Machines.** On a machine of its own, `n(N)` runs a pool of up to N copies, `each(LIST)` runs every copy of its list, and a service of `on` runs none: it places copies by a machine's name in its organization, which a machine of its own has none of, and `afk doctor` reports it. On a machine joined to a configuration with others, `n(1)` is one copy on one live machine: it is placed on the live machine whose id gives the highest first 8 bytes, read big-endian, of the SHA-256 of the service's name, a NUL byte and the id, and starts there only once no other machine runs it. So it runs on one machine only, and a machine coming or going moves only the services it wins or held. Each copy of an `each(LIST)` is placed so, as a single copy is, by its own name. `n(N)` above 1 is a pool over the configuration's machines: its `develop.0` is placed as a single copy is, and every other copy starts only where the server asks, on whichever machine it asks and at an index below N, never of the machine's own accord. A service of `on` runs on each machine whose name, as the server knows it, a pattern matches: as a pool of its own, grown by the machine, up to the N of the pattern that wins, or as every copy of the list of the pattern that wins; where no pattern matches, the machine runs nothing of the service.
- **The pool.** A pool's copies are named `.N` from the start. `develop.0` always runs. Another copy starts, at the lowest free index, when no copy is idle, and a copy idle for 10 minutes while another copy is idle stops, so an index is reused. A copy waiting at its lane before it claims anything counts as idle, its wait leaving its 10-minute clock running; a copy waiting with a run already due is never stopped for age.
- A pool adds capacity only behind a trigger that claims work, where another copy claims the next item. Behind any other trigger every copy runs its own schedule, which is a warning, and so is a pool on a lane of capacity 1.
- **Addressing.** A daemon call names the service as a string (§14.6): the plain name addresses every copy, `afkd.stop("develop", wait=true)`, a copy is `"develop.1"`, and a computed copy `"develop.#{int.to_str(i)}"`. As values, a copy is `develop.1` and a computed one `develop[i]`, each an `afkd.Service`. The names `develop.0` to `develop.9` are reserved whenever a count is above 1.
- The copies share the service's lane, place and pass (§9.2).

A pacer that every machine of the configuration runs, each on its own load:

```afk
import "svc:interval"

pacer :: service(interval) {
  every     5m
  instances on({ "*": n(1) })

  on_run proc(_run) {
    $ uptime >> pacer.log
  }
}
```

A build that runs on the machines you name, and on no other: those machines load it stopped, and it runs only where it is started, with `afk start develop/build` on that machine or `afk @orion start develop/build` from another.

```afk
import "svc:manual"

build :: service(manual) {
  instances on({ "alpha-*": n(1) })
  autostart false

  on_run proc(_run) {
    $ make release
  }
}
```

A service whose copies each run on their own account: `ACCOUNTS` maps an account's name to its Claude login dir, `each(map.keys(ACCOUNTS))` runs one copy per name, and each run looks its own name up in `run.instance`, a `str`, which `$AFKD_INSTANCE` holds too.

<!-- validate: decl -->
```afk
ACCOUNTS :: { a: "/srv/claude/a", b: "/srv/claude/b" }

bosse :: service(manual) {
  instances each(ACCOUNTS |> map.keys)

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run) {
    dir := ACCOUNTS[run.instance] ?? fail("no account #{run.instance}")
    with env.vars({ CLAUDE_CONFIG_DIR: dir }) {
      match ask builder("Take the next task in the queue, in English or 日本語.") {
        Ok(_) => {}
        Err(e) => fail("builder: #{e.message}")
      }
    }
  }
}
```

The copies of a `develop`, addressed from another service's code:

<!-- validate: steps -->
```afk
_ = afkd.restart("develop", wait=true)
_ = afkd.stop("develop.1", wait=true)
for i in 0..<3 {
  match afkd.run("develop.#{int.to_str(i)}", wait=true) {
    Ok() => {}
    Err(err) => fail("develop.#{int.to_str(i)}: #{err.message}")
  }
}
```

**Errors**

- `n takes 1 to 10 copies, not 0`, and `n takes 1 to 10 copies, not 11`, at the count, whether of `n(N)` or of an entry of `on`.
- `n takes one int, the count of copies`, for `n` written with no argument, two, or a named one.
- `each takes 1 to 10 copies, not 0`, and `each takes 1 to 10 copies, not 11`, at the list, whether of `each(LIST)` or of an entry of `on`.
- `each takes one list[str], a string per copy`, for `each` written with no argument, two, or a named one.
- `expected list[str], found map[str, int]`, and `expected list[str], found list[int]`, for an `each` of a value that is not a `list[str]`.
- `on takes a map from a machine pattern to n(N) or each(LIST)`, for `on` of a value that is not a map literal, and for an entry of it that is neither.
- `on names at least one machine pattern`, for `on({})`, and `a machine pattern is not empty`, for an entry whose key is `""`.
- `instances takes n(N), each(LIST) or on({"<pattern>": n(N), ...})`, for any other value. Hint, for a bare count such as `instances 3`: `write n(N) for a pool of up to N copies`.
- Warning: `a pool of up to 3 copies behind service(manual) adds runs, not capacity`, with the note `a pool grows with claimed work, and service(manual) claims nothing`. The count is the pool's N, or the largest above 1 of an `on`'s `n(N)` entries; `n(1)` and `each(LIST)` are no pool.
- Warning: `a pool of up to 3 copies on a lane of capacity 1 never grows`, with the note `queue "lane" (daemon.afk:3) admits one run at a time`. Hint: `give the lane more capacity, or write instances n(1)`.
- `.1 selects a service's instance copy`, for `.1` on a value that is not a service (§3.6).

### 10.7 `self` and service values

- **Service values.** A service named in code is a value of type `afkd.Service`, whose one field, `name`, is its identity as a string. It is passed to procs, stored and compared like any value. A daemon call takes a service's name, so a value is passed to one as `s.name`, and `self` as itself (§14.6).
- **`self`** is the service whose slot is running, an `afkd.Service`. It is lexical: valid only in a service's own slots, where it always means that service. A proc never sees it, so a proc that needs the service takes it as a parameter, and the slot passes `self`. `self` in a proc, a constant or a setting is an error.
- `afkd.stop(self)`, `afkd.restart(self)` and `afkd.run(self)` act after the current slot returns, and a service cannot start itself or wait on itself (§14.6).

```afk
import "afkd"

import "@acme/kanban"

develop :: service(kanban) {
  board     "Engineering — エンジニアリング"
  api_key   "REPLACE_ME"
  token     "REPLACE_ME"
  pick_from "Up for Grabs"

  on_run proc(_run, card) {
    $ ./work-on.sh #{card.key}
  }

  on_fail proc(_run, card, outcome) {
    report(self, card, outcome)
    _ = afkd.stop(self)
  }
}

report :: proc(s: afkd.Service, card: kanban.Card, outcome: afkd.Outcome) {
  if outcome.error != nil {
    $ ./notify.sh "#{s.name} failed on #{card.title}: #{outcome.error.message}"
  }
}
```

**Errors**

- `self is valid only in a service's own slots`. Hint: `a proc takes the service as a parameter, such as s: afkd.Service, and the slot passes self` in a proc, and `name the service instead` in a constant or a setting.
- `afkd.Service has no field "<field>"`. Hint: `did you mean "name"?`.
- `a service cannot start itself: it is already running`. Hint: `restart it with afkd.restart(self)`.
- `a service cannot wait on itself`. Hint: `drop wait=true: the call happens after this slot returns`.

## 11. Triggers

### 11.1 Trigger kinds

A service's kind is its trigger: what starts its runs. Its settings sit flat in the service's body, beside the service settings (§10.2).

| Kind | Package | Runs | Section |
| --- | --- | --- | --- |
| `interval` | `svc:interval` | every so often | §11.2 |
| `daily` | `svc:daily` | at times of day | §11.3 |
| `hourly` | `svc:hourly` | at minutes past each hour | §11.4 |
| `monthly` | `svc:monthly` | on days of the month | §11.5 |
| `fswatch` | `svc:fswatch` | when files change | §11.6 |
| `webhook` | `svc:webhook` | when an HTTP request arrives | §11.7 |
| `manual` | `svc:manual` | only when asked | §11.8 |
| a plugin's | its install name | as the plugin decides, one claimed item per run | §11.9 |

- **Each kind is imported.** A file that writes `service(daily)` imports `"svc:daily"`, and one that imports it `as nightly_kind` writes `service(nightly_kind)`. A plugin the file imports under a kind's name wins over that kind.
- **Lists.** A key that takes several values is a `list`, written as its items with commas between them (§5.3): `at "09:00", "17:30"`, and `at "09:00"` for one.
- **Formats.** The text of a time, a minute, a window and an address is checked with the rest of the config, so `afk validate` and the check in afkd.sh's code blocks both report a bad one at its setting's line, naming the kind and the key.
- **Coalescing.** Whatever the kind, a run never overlaps another run of its service, and an event that arrives during a run waits as one pending run (§10.4). A run started by hand, from the dashboard, `afk run` or `afkd.run(…)`, runs any kind.

The compiled-in kinds' slots:

| Kind | Slot | Parameters |
| --- | --- | --- |
| every kind | `on_start`, `on_stop` | none |
| every kind | `on_fail`, after a run that faults (§10.3) | `run: afkd.Run, outcome: afkd.Outcome` |
| `interval`, `daily`, `hourly`, `monthly`, `manual` | `on_run` | `run: afkd.Run` |
| `fswatch` | `on_run` | `run: afkd.Run, changes: list[str]` |
| `webhook` | `on_run` | `run: afkd.Run, request: webhook.Request` |

A compiled-in kind claims nothing, so none of them takes `session=Per_Item` agents (§7.5) or gains capacity from a pool above one copy (§10.6).

**Errors**

- `service kind hourly is not imported in this file`, with the note `a name from a std collection needs its import in each file that uses it`. Hint: `add import "svc:hourly" at the top of the file`.
- `unknown service kind "<kind>"` (§10.1).
- `unknown collection "core"`, for any kind imported as `core:<kind>` (§12.5). Hint: `write import "svc:daily"`.
- `unknown collection "core"`, for `import "core:schedule"`. Hint: `write import "svc:daily"; import "svc:manual"`, the file's own kinds, with the note `the schedule kinds' packages are svc:interval, svc:daily, svc:hourly, svc:monthly, svc:manual`.
- `missing required setting "<key>" for service(<kind>)` (§5.3).

### 11.2 `interval`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `every` | `duration`, or a jitter range | required | the gap between one run's end and the next run's start |
| `run_missed` | `bool` | `false` | keep the countdown across a restart, and make up a run missed while afkd was down |

- The first run starts one `every` after the service starts. Each run, whatever started it, starts the gap again from the moment it ends.
- A jitter range, `every 4m~6m`, draws a fresh gap in the range for each wait (§1.7).
- `every`, and the low end of a jitter range, must be above `0s`: a gap of `0s` would run the service back to back.
- **`run_missed`.** Without it, a restart starts the countdown over. With it, the countdown carries across the restart, and a gap that ended while afkd was down runs once when it is back.

```afk
import "svc:interval"

heartbeat :: service(interval) {
  every      30m
  run_missed true

  on_run proc(_run) {
    $ curl -fsS https://afkd.sh/ -o /dev/null
  }
}

inbox_sync :: service(interval) {
  every 4m~6m

  on_run proc(_run) {
    $ ./sync-inbox.sh --folder 受信箱
  }
}
```

**Errors**

- `missing required setting "every" for service(interval)`. Hint: `add every 5m`.
- `expected duration, found int`, for `every 5`, with the note `setting "every" takes a duration`. Hint: `a duration has a unit: write 5s or 5m`.
- `a jitter range runs from low to high` and `a jitter range needs two different durations` (§1.7).
- `every must be longer than 0s`, for `every 0s` and for a range from `0s`, `every 0s~1s`. Hint: `write a duration above 0s, such as 30m`.

### 11.3 `daily`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `at` | `list[str]` of `"HH:MM"` times | required | when each day the service runs |
| `day` | `list[time.Weekday]`: `Mon`, `Tue`, `Wed`, `Thu`, `Fri`, `Sat` and `Sun` | every day | the days it runs on |
| `timezone` | `str`, an IANA zone name | the system's | the zone `at` and `day` are read in |
| `run_missed` | `bool` | `false` | make up one time missed while afkd was down |

- `at` times are 24-hour, `"02:30"`, `"17:05"`.
- **`day`** holds `time.Weekday` members (§14.8), written bare, `day Mon, Fri`, as `time.Weekday.Fri`, or as a constant or a call at load that gives one or a list of them (§5.3). A bare `Mon` is the weekday even beside a queue or other definition named `mon`. So code compares the day it reads with the setting's own with `==`, as the second example does.
- **`run_missed`.** Without it, a time that passes while afkd is down is skipped. With it, one missed time runs once when afkd is back, however many passed.
- `timezone` names a zone such as `"Europe/Oslo"` or `"Asia/Tokyo"`, in any case: `"asia/tokyo"` is Tokyo too. A name afkd's zone database does not know is an error. `afk validate` and the daemon judge the name; the check in afkd.sh's code blocks has no zone database, so it leaves the name to them.

```afk
import "svc:daily"

standup :: service(daily) {
  at         "09:00", "13:30"
  day        Mon, Tue, Wed, Thu, Fri
  timezone   "Asia/Tokyo"
  run_missed true

  on_run proc(_run) {
    $ ./post-standup.sh --channel 朝会
  }
}
```

Payroll runs on the day a constant names, and the timesheet sync, every weekday, reads the day and reminds on that same one:

```afk
import "std:time"
import "svc:daily"
import "svc:hourly"

PAYDAY :: time.Weekday.Fri

payroll :: service(daily) {
  at  "16:00"
  day PAYDAY

  on_run proc(_run) {
    $ ./run-payroll.sh --team 経理
  }
}

timesheets :: service(hourly) {
  at      ":00"
  between "09:00", "16:00"
  day     Mon, Tue, Wed, Thu, Fri

  on_run proc(_run) {
    $ ./sync-timesheets.sh
    if time.now() |> time.weekday == PAYDAY {
      $ ./remind-timesheets.sh --due-today
    }
  }
}
```

**Errors**

- `` Invalid daily setting `at`: `25:00` is not a `HH:MM` time ``, at the setting's line.
- `day has no value "mnday"`, for `day mnday`, a word that is no member, with the note `day takes Mon, Tue, Wed, Thu, Fri, Sat or Sun`. Hint: `write one of its words, such as day Mon`. A quoted day is `Tue is a bare word here`, hint `write Tue, without quotes`.
- `expected time.Weekday, found int`, for `day [ Mon, LIMIT ]` with `LIMIT :: 3`, with the note `setting "day" takes a list[time.Weekday]`. Hint: `write one of Mon, Tue, Wed, Thu, Fri, Sat or Sun`. A lone value of another type is `expected list[time.Weekday], found Weekday`, for `day OURS` with `OURS :: Weekday.fri` of a config's own `Weekday`, which is another enum.
- `time.Weekday has no member "mnday"`, for `day time.Weekday.mnday`. Hint: `its members are time.Weekday.Mon, time.Weekday.Tue, time.Weekday.Wed, time.Weekday.Thu, time.Weekday.Fri, time.Weekday.Sat and time.Weekday.Sun`.
- `unknown name "yes"`, for `run_missed yes`. Hint: `did you mean "true"?`.
- `unknown timezone "Europe/Olso"`. Hint: `did you mean "Europe/Oslo"?`. A name with no zone near it, `"Mars/Olympus"`, has the hint `write an IANA zone name such as "Europe/Oslo", or drop the setting to use the system's zone`.

### 11.4 `hourly`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `at` | `list[str]` of `":MM"` minutes | required | the minutes past each hour the service runs at |
| `between` | `list[str]` of two `"HH:MM"` times | all day | the window of hours it runs in: from the first time, up to but not including the second |
| `day` | `list[time.Weekday]` | every day | as for `daily` |
| `timezone` | `str`, an IANA zone name | the system's | as for `daily` |
| `run_missed` | `bool` | `false` | as for `daily` |

```afk
import "svc:hourly"

office_sync :: service(hourly) {
  at       ":00", ":30"
  between  "08:00", "18:00"
  day      Mon, Tue, Wed, Thu, Fri
  timezone "Europe/Oslo"

  on_run proc(_run) {
    $ ./sync-calendar.sh --office Østfold
  }
}
```

`office_sync` runs at 08:00, 08:30 and every half hour after, the last at 17:30.

**Errors**

- `` Invalid hourly setting `at`: `09:15` is not a `:MM` minute past the hour ``.
- ``Invalid hourly setting `between`: `between` expects two `HH:MM` times (start and end)``, for a window of more or fewer times, and ``Invalid hourly setting `between`: `between` start must be before end``.
- The errors of `day`, `timezone` and `run_missed` are §11.3's.

### 11.5 `monthly`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `day` | `list` of day tokens | required | the days of the month the service runs on |
| `at` | `list[str]` of `"HH:MM"` times | required | when on each of those days |
| `timezone` | `str`, an IANA zone name | the system's | as for `daily` |
| `run_missed` | `bool` | `false` | as for `daily` |

A day token is:

- an int from `1` to `31`, the day of the month;
- `Last`, the month's last day;
- `<Ordinal>_<Weekday>`, where the ordinal is `First`, `Second`, `Third`, `Fourth`, `Fifth` or `Last`, and the weekday is `Mon`, `Tue`, `Wed`, `Thu`, `Fri`, `Sat`, `Sun` or `Weekday`, a day from Monday to Friday: `First_Mon`, `Last_Fri`, `Last_Weekday`.

A token is a bare word, as every setting's word is (§5.3). A month without the day is skipped, never moved to its last day: day `31` skips the months of 30 days and February, and `Fifth_Mon` the months with four Mondays. Each is a warning whose hint gives `Last` and `Last_<Weekday>` for the end of every month.

```afk
import "svc:monthly"

reconcile :: service(monthly) {
  day      1, 15, Last, Last_Weekday
  at       "18:00"
  timezone "UTC"

  on_run proc(_run) {
    $ ./reconcile.sh --ledger 経理
  }
}
```

**Errors**

- `day must be 1 to 31 or <the day words>, not 32`, for an int out of range.
- `day has no value "First_Funday"`, with a note listing the words. Hint: `write one of its words, such as day Last`.
- `` Invalid monthly setting `at`: `6pm` is not a `HH:MM` time ``.
- Warning: `day 31 never runs in a month shorter than 31 days`, and the same for days 29 and 30, with the note `such a month is skipped, not shifted to its last day`. Hint: `use Last or a Last_<Weekday> token for the end of every month`.
- Warning: `Fifth_Fri never runs in a month with only four Fridays`, with the same note and hint.
- The `timezone` error is §11.3's.

### 11.6 `fswatch`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `paths` | `list[str]` of paths | required | the files and directories watched; relative ones under `work_dir` |
| `events` | `list` of `create`, `modify` and `delete` | all three | the kinds of change that count |
| `match` | `list[str]` of globs | everything | only the paths that match one count |
| `ignore` | `list[str]` of globs | nothing | the paths that match one never count |
| `debounce` | `duration` | `500ms` | the quiet after the last change before the run starts; no jitter range |

- A relative path in `paths` is read against the service's `work_dir`, and a path that starts with `~` is an error: write the home directory out.
- The depth a watch reaches is its globs': `match "**/*.md"` counts Markdown files at any depth.
- **Debounce.** Each change that counts starts the quiet window again, and the service runs once after `debounce` of quiet, so a burst of saves is one run.
- **`changes`.** `on_run proc(run, changes)` is passed the path of every change that counted in the window that started the run: relative to `work_dir` when it is under it, else absolute, each once, sorted. A run started by hand is passed an empty list, and a window it interrupted keeps its paths for its own run.

```afk
import "std:env"
import "svc:fswatch"

HOME :: env.get("HOME") ?? "/root"

notes :: service(fswatch) {
  paths    "docs", "#{HOME}/メモ"
  events   Create, Modify
  match    "**/*.md"
  ignore   "**/node_modules/**", "**/.git/**"
  debounce 2s

  work_dir "/srv/site"

  on_run proc(_run, changes) {
    if len(changes) == 0 { return }
    for path in changes {
      $ ./render.sh #{path}
    }
  }
}
```

**Errors**

- `a path in paths cannot start with ~`. Hint: `write "#{HOME}/…", with HOME :: env.get("HOME") ?? "/root"`.
- `events has no value "Modfy"`, with the note `events takes Create, Modify or Delete`. Hint: `did you mean "Modify"?`.
- `debounce takes no jitter range`. Hint: `write one duration`.
- `parameter "changes" of on_run is list[str] under service(fswatch), not list[int]` (§10.3).

### 11.7 `webhook`

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `secret` | `str` | required | the last segment of the hook's URL, `/hook/<secret>` |
| `listen` | `str`, `host:port` | `"127.0.0.1:8787"` | the address the hook's server listens on |

- **The secret is the credential.** A request to `/hook/<secret>` runs the service whose secret it names, and any other path is answered `404`. An empty secret is an error, and a secret under 32 characters a warning.
- **Shared servers.** Services with the same `listen` share one server, and each request is routed by its secret.
- **One pending request.** A request that arrives while a run is in flight replaces any that is still waiting, so the next run gets the latest.
- **`request`.** `on_run proc(run, request)` is passed the request that rang. A run started by hand is passed an empty one.

| Field | Type | Holds |
| --- | --- | --- |
| `method` | `str` | the method as sent, such as `POST` |
| `path` | `str` | the path with its secret replaced, `/hook/***`, then `?` and the query string when one was sent; the secret never reaches a run |
| `headers` | `map[str, str]` | each header by its lower-cased name, its value trimmed; a header sent twice has its values joined with `", "` |
| `body` | `str` | the body's `Content-Length` bytes, as text |

- A body over 64 KiB is refused with `413` before anything runs. A chunked body, which declares no length, arrives empty.
- The body is whatever the sender wrote: treat it as untrusted text, passed to a command as one quoted argument (§4.10), never spliced into one.

```afk
import "std:env"
import "svc:webhook"

deploy :: service(webhook) {
  secret env.get("DEPLOY_HOOK_SECRET") ?? fail("DEPLOY_HOOK_SECRET is unset")
  listen "127.0.0.1:8787"

  on_run proc(_run, request) {
    event := request.headers["x-github-event"] ?? "none"
    if request.method != "POST" || event != "push" { return }
    $ ./deploy.sh --event #{event} --payload #{request.body}
  }
}
```

**Errors**

- `missing required setting "secret" for service(webhook)`. Hint: `add secret "…"`.
- `` Invalid webhook setting `secret`: setting `secret` must not be empty (an empty secret is an open door any request runs) ``. Hint: `set a random secret of at least 32 characters`.
- Warning: `webhook secret is shorter than 32 characters`, with the note `the secret is the only credential the trigger has`.
- `` Invalid webhook setting `listen`: `localhost` is not a valid `host:port` address ``.
- `webhook.Request has no field "<field>"`. Hint: `its fields are method, path, body and headers`.

### 11.8 `manual`

`manual` has no keys. Its service runs only when asked: from the dashboard, with `afk run`, or from code with `afkd.run(…)`.

```afk
import "svc:manual"

release :: service(manual) {
  work_dir "/srv/app"

  on_run proc(_run) {
    $ ./release.sh --notes "リリースノート — release notes"
  }
}
```

**Errors**

- `unknown setting "every" for service(manual)`, for a key of another kind. Its hint lists the service's keys.

### 11.9 Plugin trigger kinds

A plugin that provides trigger kinds makes them kinds in the files that import it, named as worker kinds are (§7.1): `service(kanban)` for the kind its manifest marks main, `service(kanban.pr)` for any other. A tracker is such a plugin: each run works on one item it claims, such as a card. How a manifest declares its kinds, settings, slots and handle types is chapter 13.

**Settings.** A plugin kind takes the settings its manifest declares. A kind that claims work also takes two that afkd reads itself, which shadow any manifest key of the same name:

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `every` | `duration`, or a jitter range | `30s` | the gap between two checks for work; the first check is at once |
| `max_attempts` | `int`, at least 1 | `1` | the attempts one item gets |

A claimed item's new comments are always read back into its run when the plugin can read them: every 25-35 s while the run lasts, a fresh draw in that range for each read, and once more after its last agent stops. There is no setting for it.

**Slots.** The kind's manifest declares its run slots and hooks and what each is passed. A tracker's are typically:

| Slot | When | Parameters |
| --- | --- | --- |
| `on_claim` | after the claim, before the run | `card: kanban.Card` |
| `on_run` | the run | `run: afkd.Run, card: kanban.Card` |
| `on_done` | after a run that ended well | `run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome` |
| `on_park` | after a run that parked, waiting on a person's reply | the same |
| `on_fail` | after a run that failed | the same |

- **The item.** The claimed item is passed as the plugin's handle (§2.10). It reads `id`, the plugin's own id for the item, `key`, the key afkd holds its claim under, and the fields its handle type declares, as the plugin sent them when it handed the item over. They are not fetched again for the post-run hooks. Reading a declared field the plugin did not send fails the run, as in `@acme/kanban sent no title for this card`.
- **The outcome.** A post-run hook is passed the deciding attempt's `afkd.Outcome`: `duration`, the attempt's; and `error`, an `afkd.Error?`, `nil` in `on_done` and `on_park`, and in `on_fail` an error whose `message` is the fault, `failed` when it failed with no reason. Cost and turns are on each agent call's reply (§7.4), not on the outcome.
- **Where hooks run.** A post-run hook runs in the deciding attempt's directory, so its `run` is that attempt's. `on_claim` runs before any run exists, so it is passed no run.
- **afkd executes the hook, the plugin does each action.** afkd executes a hook's statements in order, as any slot's. Each action call in it, `kanban.move_to(…)`, is one request to the plugin, which runs it with its own credentials. afkd never retries an action: a retry is the plugin's to make. The claim itself is the plugin's, and is not configured: taking it, releasing it, and the attempts `max_attempts` allows.
- **A kind with no `on_fail` of its own** gets the service's, `on_fail proc(run, outcome)` (§10.3), passed no item: it runs after each attempt that faults, in that attempt's directory, since each attempt is a run (§10.5). A kind that declares an `on_fail`, as the tracker above does, keeps its own, which runs once after the item's last attempt.
- **A failing `on_claim`** gives the claim back and fails the run: `on_run` never starts.
- **A failing `on_done`, `on_park` or `on_fail`** is logged, and never changes the run's outcome.

```afk
import "std:duration"

import "@acme/kanban"

develop :: service(kanban) {
  board        "Engineering — エンジニアリング"
  api_key      "REPLACE_ME"
  token        "REPLACE_ME"
  pick_from    "Up for Grabs"
  every        1m~3m
  max_attempts 2

  on_claim proc(card) {
    match kanban.add_member(card) {
      Ok() => {}
      Err(added) => fail("kanban.add_member: #{added.message}")
    }
    match kanban.move_to(card, "In Progress", at=Top) {
      Ok() => {}
      Err(moved) => fail("kanban.move_to: #{moved.message}")
    }
  }

  on_run proc(run, card) {
    $ ./work-on.sh #{card.key} #{card.title} #{run.scratch_dir}
  }

  on_done proc(_run, card, outcome) {
    match kanban.comment(card, "Landed in #{duration.to_str(outcome.duration)} — 完了") {
      Ok() => {}
      Err(err) => fail("kanban.comment: #{err.message}")
    }
  }

  on_park proc(_run, card, _outcome) {
    _ = kanban.add_label(card, "waiting on a reply")
  }

  on_fail proc(run, card, outcome) {
    if outcome.error == nil { return }
    match kanban.comment(card, "Failed in #{run.id}: #{outcome.error.message}") {
      Ok() => {}
      Err(err) => fail("kanban.comment: #{err.message}")
    }
  }
}
```

**Errors**

- `kanban.card is the main kind of plugin kanban`, for the main kind spelled out. Hint: `write service(kanban)`.
- `plugin plain marks no main service kind`, for `service(plain)` of a plugin that marks none. Hint: `name one of its kinds: service(plain.check)`.
- `kanban.fast is an agent kind, not a service kind`. Hint: `declare an agent of it: agent(kanban.fast)`.
- `unknown service kind "kanban.prs"`. Hint: `did you mean "kanban.pr"?`. For a plugin the file does not import it is `no plugin named kanban is imported in this file: add import "@acme/kanban"`.
- `max_attempts must be at least 1, not 0`.
- `unknown setting "poll_interval" for service(kanban)`. Hint: `did you mean "every"?`: a claiming kind waits between checks with `every`, as `interval` does.
- `on_claim under service(kanban) takes no run: it runs before any run exists`, and the other slot errors (§10.3).
- Fails the run: `@acme/kanban sent no title for this card`, when code reads a declared field the plugin did not send.

## 12. Packages and imports

A config is a tree of packages rooted at one entry file. Every name in it resolves at load, and nothing beyond the keywords and the prelude is there without an import.

```text
~/.config/afkd/
  daemon.afk                package main: the entry file and its directory
  shared/lanes.afk          package shared
  clients/acme/deploy.afk   package clients/acme
  plugins/@acme/kanban/      an installed plugin, never a package directory (chapter 13)
```

### 12.1 Packages

- A package is one directory. Its files are the `.afk` files directly in it, and each subdirectory is a package of its own.
- Its name is its path from the config root, as an import writes it: `clients/acme/` is package `clients/acme`, and `shared/` is package `shared`. Every segment of the path is `lower_snake` (§1.5) and not a reserved word (§1.6), so a name is a valid branch name and holds no `.`. A directory with a segment that is not is an error at the import that names it, whichever segment it is.
- No file names its package: a `package` line is an error (§1.1). So a file cannot drift from its folder, and a copy of it in another directory loads only through an import of that directory.
- Every top-level name of a package is visible to every file of the package and, as `pkg.name`, to every file that imports it. There is one private name: a `main` proc of package main is local to its file (§18.1).
- A name is declared once per package, across all of its files (§5.1), except that each file of package main may declare its own `main` proc, which no other file can name, and which is named by its file, `main~a`, so adding or reordering files renames none. The same name in two packages is two declarations, `shared.deploy` and `clients/acme.deploy`.

The directory-name errors are §1.5's and §1.6's.

### 12.2 The entry file and package main

- `afkd`, `afk validate` and `afk doctor` load the entry file the command line names. Without one they load `daemon.afk` in afkd's config directory: `$AFKD_HOME`, else `$XDG_CONFIG_HOME/afkd`, else `~/.config/afkd`.
- An entry file run by hand that declares a `main` proc is a script: it is loaded alone and run once (chapter 18). Loaded by the daemon, one that also declares a service is a daemon config, and its `main` a proc nobody calls.
- The entry file's name ends in `.afk`. One that does not is refused before it is read, and no other file is read in place of a missing `daemon.afk`.
- The entry file's directory is the **config root**. It is package `main`, whatever the directory is called, and every other `.afk` file directly in it is a file of main too.
- `main` cannot be imported, and no other directory is package main.
- Only package main holds the `daemon { … }` block (§15.1). Anything else it declares, any package may declare.
- A first run that finds no `daemon.afk` at the default path seeds a commented one there, and never overwrites one.

**Errors**

Both are `afk validate`'s own, each the load's one row (§16.2), and the verdict says `(stopped early; fix and re-run)`:

- `Not a .afk config file: <path>`, for an entry file whose name does not end in `.afk`. Fix: `Name it with the .afk extension`.
- `Main config not found: <path>`, for an entry file that does not exist. Fix: `Create it, or pass a path`.

A tree of three packages, each file a fence of its own:

<!-- validate: file daemon.afk -->
```afk
// daemon.afk: package main
import "svc:daily"

import "clients/acme" as acme_client
import "shared"

nightly :: service(daily) {
  at "02:30"

  work_dir shared.REPO
  queue    shared.heavy
  env      { REGION: acme_client.REGION }

  on_run proc(_run) {
    $ cargo test --workspace
  }
}

daemon {
  runs_dir "/srv/afkd/runs"
}
```

<!-- validate: file shared/lanes.afk -->
```afk
// shared/lanes.afk: package shared
REPO :: "/srv/afkd"

heavy :: queue { capacity 2 }
```

<!-- validate: file clients/acme/deploy.afk -->
```afk
// clients/acme/deploy.afk: package clients/acme, which imports shared too
import "svc:manual"

import "shared"

REGION :: "東京 — Tokyo"

deploy :: service(manual) {
  queue shared.heavy

  on_run proc(_run) {
    $ ./deploy.sh --region #{REGION}
  }
}
```

The services are `nightly` and `clients/acme.deploy`, whatever name `daemon.afk` imports their package under.

### 12.3 What loads

- **Only what is imported.** afkd reads the config root's own files and the directories that imports reach, and nothing else. It never walks the tree, so a directory nothing imports, broken files and all, never affects a load.
- **Package files.** In a directory it reads, only the files ending in `.afk` are package files, and anything whose name starts with `.` is skipped. Symlinks are followed, to a file or to a directory. A file is at most 4 MiB, and one past that is refused before more of it is read (§1.1).
- **Test files.** A file ending in `_test.afk`, `commits_test.afk` beside `commits.afk`, is a test file of its directory's package, and no package file: a directory holding only test files is no package. Every load but `afk test`'s and `afk lint`'s skips test files, a broken one included, and drops the test blocks of the files it reads, so a test adds nothing to a configuration (§19).
- **Not packages.** `plugins/` holds installed plugins and is never a package directory (chapter 13).
- **One path, one package.** Identities are `pkg.name` (§12.7) and a package is named by its whole path, so `a/tools` and `b/tools` are two packages, `a/tools.run` and `b/tools.run`, and both load. Two packages clash only when their names are the same: a conf pack's package, which its leaf names, against a directory directly under the config root of that name, or two conf packs that share a leaf (§13.10). The later import is the error, naming both directories.
- **A service never shares a run directory.** A service of package main named like the first segment of a loaded package's path, `harbor` beside `harbor/webapp`, is an error at that package's first import: the service's runs and the package's would both go under `runs/harbor/`.
- **Depth first.** Imports are followed depth first, each package's files in name order and each file's imports in source order. The package loaded first keeps its name, so the same import takes the blame on every load.
- **Nothing is fatal.** A file or directory that cannot be read is an error at its start, and the load goes on, so one `afk validate` reports every problem in the tree.

**Errors**

- `two packages named "<name>": <dir>/ and <dir>/`, as in `two packages named "tools": tools/ and plugins/@local/tools/`, with the note `tools/ is loaded first (daemon.afk:1)`, for a conf pack and a directory at the root of its leaf's name (§13.10). Hint: `a conf pack's package is named by its leaf, as a directory at the config root is, and no two loaded packages may share a name: rename the directory`.
- `the service "<name>" and the package "<path>" share runs/<name>/`, as in `the service "harbor" and the package "harbor/webapp" share runs/harbor/`, at the package's first import. Hint: `rename the service or the directory`.
- `cannot read the file: <reason>` and `cannot read the directory: <reason>`, with the host's reason.
- `the file is not UTF-8 text` and `file larger than 4 MiB` (§1.1).

### 12.4 `import`

```text
file        = { import_decl } { decl | daemon_block }
import_decl = 'import' string_lit [ 'as' identifier ]
```

An import names a package directory, an installed plugin or a std package:

| Import | Loads | Binds |
| --- | --- | --- |
| `import "shared"` | the package in `shared/` | `shared` |
| `import "clients/acme"` | the package in `clients/acme/` | `acme` |
| `import "@acme/kanban"` | an installed plugin (chapter 13) | its leaf, `kanban` |
| `import "afkd"` | the runtime's own std package, in no collection (§12.5) | `afkd` |
| `import "std:fs"` | a std package of its `std` collection, the library | `fs` |
| `import "svc:daily"` | a std package of its `svc` collection | `daily` |
| `import "ai:claude"` | a std package of its `ai` collection | `claude` |

- **Paths start at the config root.** A package's path is its directory's `/`-separated path from the root, whichever file imports it, so moving a file never changes its imports.
- **A path is plain.** It is a string with no `#{…}`, it is not empty, and it is relative: no leading `/`, no `..`, no empty or `.` segment, and no trailing `/`. It does not start with `plugins`. A directory that does not exist, or holds no `.afk` file, is an error whose note lists the importable directories directly under the root.
- **`@` is a plugin, `:` is std.** A path that starts with `@` is always a plugin, and a package's never does. A path that is `afkd` or holds a `:` is always a std import, so a directory named `afkd` directly under the root is never read as a package, and a config root that holds one with a `.afk` file is a load error, while a nested `lib/afkd`, which binds `afkd`, can be imported. `core`, which names no package but whose import the loader reads as `afkd`'s, is a std import too (§12.5).
- **Imports come first.** Every import stands before the file's first declaration and its `daemon` block.
- **`afk fmt` lays the imports out in sections.** First the std imports, `afkd`, `std:`, `ai:` and `svc:`, with `import "afkd"` first among them, then the plugins, `@scope/name`, then the config's own packages, each section by path. It puts one blank line between two sections and none inside one, whatever the source has, and a section with no imports leaves no blank line. The leading comments of the first import written, up to their last blank line, are the file's header and stay at the top; any other comment moves with its import, with the section's blank line above it.
- **Per file.** Each file lists its own imports. An import in one file makes nothing visible in its siblings.
- **Importing loads.** Importing a package loads it, its services included, even when the file uses none of its names.
- **`as` renames any import**, package, plugin or std, whether or not anything clashes: `import "clients/acme" as acme_client` gives `acme_client.deploy`. In that file the import binds only its `as` name, never its default, the path's last segment. The rename is per file, so a sibling that imports the same package without `as` reaches it under its default, and the package's identity stays its whole path (§12.7): `import "wharf/webapp" as wharf_webapp` is still `wharf/webapp.build_service`. The `as` name is `lower_snake` and not a reserved word. An `as` equal to the default renames nothing, which is a warning.
- **One name per file.** No two imports of a file bind one name, and no import is repeated in one file. Two paths that end in one segment, `harbor/webapp` and `wharf/webapp`, are two packages that bind one name in a file importing both, so one of them takes `as`. No name the program declares is equal to a name its file imports: a top-level name in the file that imports it, a local, a parameter, a loop variable or a binding there. A top-level name declared in another file of the package equal to a name a file imports is an error at the import, `` `report` is already a top-level name of package apps ``, which can take another name with `as` (§12.6).
- **No cycles.** A cycle of imports is an error that names the chain, and so is a package that imports itself.
- **Bounded depth.** A package loads at most 64 imports away from main. An import past that is an error naming the chain, the depth being that of the first path the loader follows to the package (§12.3).

**Errors**

- `imports come before any declaration`. Hint: `move it up, before the first declaration`.
- `an import path is empty`. Hint: `name a directory under the config root, as in import "shared"`.
- `an import path is a plain string`, for one that interpolates. Hint: `an import names a package or plugin; it cannot interpolate`.
- `an import path is relative to the config root`. Hint: `write import "srv/shared"`, the path without its `/`.
- `an import path cannot go up with ".."`. Hint: `import paths start at the config root, whichever file imports them`.
- `an import path has no empty or "." segments`, and `an import path has no trailing "/"`. Hint: `write import "shared"`, the path cleaned.
- `plugins/ holds installed plugins, not packages`. Hint: `import a plugin by its name: import "@acme/kanban"`.
- `no package directory "<path>" under the config root`, with the note `importable directories: shared`, or `the config root has no package directories`. Hint: `did you mean import "shared"?`, or `create the directory, or import one the note lists`.
- `"<path>/" holds no .afk file, so it is not a package`, with the same note. Hint: `add a .afk file to it, or import a directory the note lists`.
- `afkd/ is not read, since "afkd" is the runtime's package`, at line 1 of the first `.afk` file of an `afkd/` directory directly under the root, so its services do not vanish without a word. Hint: `rename the directory, and import it by its new name`.
- `` `main` cannot be imported ``. Hint: `package main is the entry file's directory; move what others need into a package of its own`.
- `import cycle: apps -> shared -> apps`. Hint: `move what the packages share into one that each of them imports`. For a package that imports itself it is `import cycle: apps -> apps`, hint `a package sees its own names without importing itself`.
- `import chain deeper than 64: main -> p1 -> … -> p65`. Hint: `import the package from one nearer daemon.afk`.
- `package "<path>" is imported twice in this file`, and `"@acme/kanban" is imported twice in this file` for a plugin or `"std:fs" …` for a std package, with the note `the first is here (daemon.afk:1)`. Hint: `delete this import`.
- `two packages imported in this file are both named <name>`, with the note `the first is here (daemon.afk:1)`. Hint: `import one of them under another name: import "wharf/webapp" as webapp_pkg or import "harbor/webapp" as webapp_pkg`.
- `<what> "<name>" is not lower_snake`, for an `as` name, where `<what>` is `package name`, `plugin name` or `std package name`: `std package name "Rt" is not lower_snake`. Hint: `rename it to "rt"`.
- `"<word>" is a reserved word and cannot be a name`, for `as queue` (§1.6).
- Warning: `"as shared" renames nothing: the import binds shared without it`. Hint: ``drop `as shared` ``.
- Warning: `fs is imported but never used`, at the import's path and naming the import as its file would use it, its `as` name when it has one, for an import whose name nothing in its file names (§16.4's `unused-import`). Hint: ``remove the line import "std:fs"``, the import as written. Like `unused-value`, the checker reports it, so the site's checker and a doc block's check show it as `afk lint` does. An import is used only by the file that holds it: another file of the same package that names it does not count. An import of a package or a conf pack that declares a service, or whose own imports reach one, is never reported, since importing loads its services.

### 12.5 Std imports

Everything the language provides beyond its keywords and the prelude comes from afkd's own package, `afkd`, the runtime's, and from its three collections, `std`, the library, `svc`, the compiled-in service kinds, and `ai`, the compiled-in agent kinds, imported per file as a package is:

| Import | Binds | Provides | Section |
| --- | --- | --- | --- |
| `import "afkd"` | `afkd` | the runtime's types, `afkd.Run`, `afkd.Outcome`, `afkd.Scope`, `afkd.Service`, `afkd.Jail`, `afkd.Queue`, `afkd.Priority`, `afkd.Daemon`, `afkd.Process_Result`, `afkd.Process_Error`, `afkd.Error` and `afkd.Daemon_Error`, the daemon's calls, `afkd.start`, `afkd.stop`, `afkd.restart`, `afkd.run`, `afkd.reload`, `afkd.quit`, `afkd.get_capacity`, `afkd.set_capacity`, `afkd.reset_capacity` and `afkd.connect`, and `afkd.is_stopping` | §2.8, §2.9, §14.6, §14.7 |
| `import "std:fs"` | `fs` | `fs.read_file`, `fs.write_file`, `fs.is_file`, `fs.is_dir`, `fs.exists`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.list_dir`, `fs.glob`, `fs.copy`, `fs.move`, `fs.append_file`, `fs.stat`, `fs.sha256`, `fs.symlink`, `fs.temp_dir`, `fs.lock`, `fs.Stat`, `fs.Error` | §14.3, §14.13 |
| `import "std:git"` | `git` | `git.fetch`, `git.is_merged`, `git.worktree`, `git.rev_parse`, `git.current_branch`, `git.is_clean`, `git.changed_files`, `git.checkout`, `git.reset`, `git.rebase`, `git.add`, `git.commit`, `git.push`, `git.clone`, `git.Error` | §14.4 |
| `import "std:env"` | `env` | `env.get`, `env.vars` | §14.5 |
| `import "std:time"` | `time` | `time.sleep`, `time.now`, `time.since`, `time.to_unix`, `time.from_unix`, `time.today`, `time.add`, `time.weekday`, `time.format`, `time.parse`, `time.to_str`, `time.Time`, `time.Weekday`, `time.Error` | §14.8 |
| `import "std:int"` | `int` | `int.from_str`, `int.to_str`, `int.Error` | §14.9 |
| `import "std:float"` | `float` | `float.from_str`, `float.to_str`, `float.Error` | §14.9 |
| `import "std:bool"` | `bool` | `bool.from_str`, `bool.to_str`, `bool.parse_str`, `bool.Error` | §14.9 |
| `import "std:duration"` | `duration` | `duration.to_str` | §14.27 |
| `import "std:json"` | `json` | `json.decode`, `json.encode`, `json.Error` | §14.10 |
| `import "std:io"` | `io` | `io.read_line`, `io.print`, `io.println`, `io.eprintln` | §14.11 |
| `import "std:os"` | `os` | `os.platform`, `os.hostname`, `os.which` | §14.12 |
| `import "std:re"` | `re` | `re.match`, `re.find_all`, `re.replace`, `re.Error` | §14.14 |
| `import "std:math"` | `math` | `math.round`, `math.floor`, `math.ceil`, `math.abs`, `math.pow`, `math.min`, `math.max`, `math.sum` | §14.15 |
| `import "std:csv"` | `csv` | `csv.decode`, `csv.decode_rows`, `csv.encode`, `csv.Error` | §14.16 |
| `import "std:net"` | `net` | `net.http_get`, `net.http_post`, `net.http_request`, `net.Http_Response`, `net.Http_Error` | §14.17 |
| `import "std:path"` | `path` | `path.join`, `path.base`, `path.dir`, `path.ext`, `path.abs`, `path.home` | §14.18 |
| `import "std:str"` | `str` | `str.split`, `str.join`, `str.lines`, `str.trim`, `str.trim_start`, `str.trim_end`, `str.replace`, `str.contains`, `str.starts_with`, `str.ends_with`, `str.lower`, `str.upper`, `str.slice`, `str.sha256`, `str.from_enum` | §14.19, §14.13 |
| `import "std:rnd"` | `rnd` | `rnd.int`, `rnd.float`, `rnd.uuid_v4` | §14.20 |
| `import "std:fn"` | `fn` | `fn.compose`, `fn.partial` | §14.21 |
| `import "std:list"` | `list` | `list.push`, `list.concat`, `list.contains`, `list.sort`, `list.reverse`, `list.unique`, `list.slice`, `list.map`, `list.filter`, `list.any`, `list.all`, `list.find`, `list.sort_by` | §14.24 |
| `import "std:map"` | `map` | `map.keys`, `map.values`, `map.has_key`, `map.delete` | §14.25 |
| `import "std:result"` | `result` | `result.is_ok`, `result.is_err` | §14.26 |
| `import "svc:interval"` | `interval` | the service kind `interval` | §11.2 |
| `import "svc:daily"` | `daily` | the service kind `daily` | §11.3 |
| `import "svc:hourly"` | `hourly` | the service kind `hourly` | §11.4 |
| `import "svc:monthly"` | `monthly` | the service kind `monthly` | §11.5 |
| `import "svc:manual"` | `manual` | the service kind `manual` | §11.8 |
| `import "svc:fswatch"` | `fswatch` | the service kind `fswatch` | §11.6 |
| `import "svc:webhook"` | `webhook` | the service kind `webhook`, `webhook.Request` | §11.7 |
| `import "ai:claude"` | `claude` | the agent kind `claude`, `claude.Agent`, `claude.Session`, `claude.Error`, `claude.session` | §7, §14.23 |
| `import "ai:codex"` | `codex` | the agent kind `codex`, `codex.Agent`, `codex.Session`, `codex.Error`, `codex.session` | §7, §14.23 |

- **Under one name, in one file.** A std import binds its name in that file only: the table's, or its `as` name. `import "std:fs" as std_fs` gives `std_fs.read_file` and `std_fs.Error`, `import "svc:interval" as periodic` gives `service(periodic)`, `import "svc:webhook" as hook` gives `service(hook)` and `hook.Request`, and `import "ai:claude" as claude_agent` gives `claude_agent.agent(…)` and `claude_agent.Agent`.
- **No std name is reserved but `test`.** `test` is the word of a test block (§19.1), so no other import may be named it, `import "std:fs" as test`, and only `import "std:test"` binds it (§14.28). In a file that does not bind a std name, a std package's name is free: a package of the config named `claude`, a proc named `fs` beside `import "std:fs" as std_fs`, or a parameter named `afkd` in a file that does not import `afkd`; in a file that binds it, no local, parameter or declaration takes it (§12.6). Within a file, a std import's name equal to a package's, a plugin's or another std import's is an error at the std import, whose hint renames one of the two.
- **Built in.** The keywords and the prelude (§14.2) need no import. A value of an `afkd` type that arrives without the import, such as a slot's `run` or `sh`'s result, is usable: only writing the type's name, `afkd.Run`, needs `import "afkd"`.
- **Settings files.** A plugin's config file takes no imports, and reads `env.get(…)` without one (§13.9).
- **A missing import is one error.** A std name a file uses without its import is an error once per file and missing import, at the first use, whose hint writes the import: `fs.read_file(…)` without `import "std:fs"`, and `claude.agent(…)` without `import "ai:claude"`. The name still resolves to what it names, so nothing more is reported about it. A file that imports the package under another name has no such fallback: beside `import "std:fs" as std_fs`, `fs` is an unknown name, whose hint names `std_fs`.
- **A recognised misspelling** is the unknown type it is, whose hint names the spelling to write and the import it needs: the bare `Process_Result` is `unknown type "Process_Result"`, hint `write afkd.Process_Result, and add import "afkd" at the top of the file`.
- **`core` names no package.** `import "core"` and `import "core:daemon"`, with or without `as`, are each the unknown collection `core` at the whole import, whose hint writes `import "afkd"` in its place, `as` and all. The import binds the `afkd` package under the name its hint writes, so the file's other misspellings report their own fixes in the same pass. `core.Run`, and every other `core.<Type>` of an `afkd` type, is an unknown type whose hint writes `afkd.Run`. `daemon` names nothing, so `daemon.reload()` and every other daemon call read off it is an unknown name whose hint writes `afkd.reload()`. Any other `core.<Type>`, such as `core.Agent`, is an unknown type with the hint any qualified type gets.
- **`core:schedule`** is not a package: each schedule kind is a package of its own. Its import is the unknown collection `core`, whose hint writes the imports to put in its place, those of the schedule kinds the file's services name, and those kinds then resolve as if imported (§11.1).
- **The library is the `std` collection.** `import "core:fs"`, or any other of the twenty-two library packages imported as `core:<name>`, with or without `as`, is the unknown collection `core` at the whole import, whose hint writes the `std` import in its place, `as` and all: `write import "std:fs" as files`. The import still binds the package, so nothing more in the file is reported about it.
- **A service kind is a `svc` package.** `import "core:daily"`, or any other of the seven kinds imported as `core:<kind>`, with or without `as`, is the unknown collection `core` at the whole import, whose hint writes the `svc` import in its place, `as` and all: `write import "svc:daily" as clock`. The import still binds the kind, so the file's `service(daily)` reports nothing more.

```afk
import "afkd" as rt
import "ai:claude" as claude_agent
import "std:env"
import "std:fs" as std_fs
import "std:int"
import "svc:webhook" as hook

reviewer :: agent(claude_agent) { model "opus" }

// `fs` is a free name here: this file binds std:fs as std_fs.
fs :: proc(path: str) -> bool {
  std_fs.is_file(path)
}

/// Whether the run's scratch directory holds the ready marker.
///
/// Parameters:
///   run : The run whose scratch directory is looked in.
///
/// Returns whether the marker is there.
ready :: proc(run: rt.Run) -> bool {
  fs("#{run.scratch_dir}/ready — 準備")
}

triage :: service(hook) {
  secret env.get("TRIAGE_HOOK_SECRET") ?? fail("TRIAGE_HOOK_SECRET is unset")

  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(run, request) {
    if !ready(run) { return }
    count := (request.headers["x-retry-count"] ?? "0") |> int.from_str |> ok ?? 99
    if count > 3 { return }
    reply: result[str, claude_agent.Error] = ask reviewer(request.body)
    match reply {
      Ok(_) => {}
      Err(e) => fail(e.message)
    }
  }
}
```

**Errors**

- `unknown collection "<name>"`, as in `unknown collection "acme"`, and `unknown collection "core"` for any `core:` path, and `unknown collection "vendor"` for any `vendor:` path, each with this hint but the paths below, whose hint writes the import they mean. Hint: `the library comes from std, as in import "std:fs", service kinds from svc, as in import "svc:daily", and agent kinds from ai, as in import "ai:claude"; the runtime's own package is import "afkd"`.
- `unknown std package "<path>"`, `unknown service package "<path>"` and `unknown agent package "<path>"`, with the note `the std packages are std:fs, std:git, std:env, std:time, std:int, std:float, std:bool, std:duration, std:json, std:io, std:os, std:re, std:math, std:csv, std:net, std:path, std:str, std:rnd, std:fn, std:list, std:map, std:result, std:test`, `the service packages are svc:interval, svc:daily, svc:hourly, svc:monthly, svc:manual, svc:fswatch, svc:webhook`, or `the agent packages are ai:claude, ai:codex`. Hint: `write import "std:fs" for fs.remove_file and fs.remove_dir`, for `import "std:remove"`, where the path's name and a `_` begin the calls of exactly one package of its collection; else `did you mean import "std:git"?`, or `import one of the packages the note lists`.
- `"<name>" is also a <what> imported in this file`, where `<what>` is `package`, `plugin` or `std package`, with the note `the package import is here (daemon.afk:3)`. Hint: `import one of them under another name: import "svc:daily" as std_daily or import "shared" as shared_pkg`, with `claude_agent` for an agent package.
- `<name> is not imported in this file`, as in `fs is not imported in this file`, `service kind hourly is not imported in this file` and `agent kind claude is not imported in this file`, with the note `a name from a std collection needs its import in each file that uses it`. Hint: `add import "std:fs" at the top of the file`.
- `unknown type "core.Run"`, and the same for each `afkd` type and for the bare `Process_Result`, with that note. Hint: `write afkd.Run, and add import "afkd" at the top of the file`, or `write afkd.Run` in a file that imports it. In a file that imports it as `rt`, the hint is `write rt.Run`.
- `unknown collection "core"`, for `import "core"` and `import "core:daemon"`, at the whole import. Hint: `write import "afkd"`, with the import's `as` when it has one, as in `write import "afkd" as rt`. A file with both imports also gets `"afkd" is imported twice in this file` at the second (§12.4).
- `unknown name "daemon"`, for a daemon call read off `daemon`. Hint: `reload is in afkd: afkd.reload`, under the name the file imports `afkd` as.
- `unknown name "fs"`, beside `import "std:fs" as std_fs`. Hint: `this file imports "std:fs" as std_fs: write std_fs.exists`. For a kind it is `unknown agent kind "claude.agent"`, hint `this file imports "ai:claude" as claude_agent: write claude_agent.agent(…)`.
- `unknown collection "core"`, for each of the twenty-two library packages imported as `core:<name>`, at the whole import. Hint: `write import "std:fs"`, with the import's `as` when it has one, as in `write import "std:fs" as files`. The import still binds the package, so nothing more in the file is reported about it.
- `unknown collection "core"`, for any of the seven kinds imported as `core:<kind>`. Hint: `write import "svc:daily"`, with the import's `as` when it has one.
- `unknown collection "vendor"`, for `import "vendor:claude"` and the same for `codex`, at the whole import. Hint: `write import "ai:claude"`, with the import's `as` when it has one, as in `write import "ai:claude" as cl`. The import still binds the kind's package, so nothing more in the file is reported about it.
- `unknown collection "core"`, for `import "core:schedule"` (§11.1).

### 12.6 Name resolution

A name that is not dotted resolves to the first of these that has it:

1. a local or a parameter of the enclosing proc or slot (§4.3, §6.2);
2. a local definition of an enclosing block, innermost first (§5.4);
3. a top-level name of the file's package;
4. a package, plugin or std package the file imports, under its default or `as` name;
5. the prelude (§14.2) and the built-in jail `unconfined` (§8.3).

- **No hiding.** No name a program declares hides another already in scope. A local, a typed or destructured local, a parameter (of a proc, a slot's proc, a local proc or a proc written inline), a loop variable, a name a `match` arm or a pattern `if` binds, a local definition, a top-level declaration and a type parameter are each refused when its name is one of levels 1 to 5, the built-in jail `unconfined` among them, or a type parameter of the proc around it, at the declaration (§4.3, §5.4, §6.2, §6.7). The locals a local definition sets aside count too, so a local proc's parameter takes no name of the code around it. The error is one for all of them, `` `<name>` is already <what> `` (§4.3). A prelude word that is also a definition kind, `queue`, keeps the reserved-word error (§1.6). Two of one name in one block or frame keep their own errors (`"<name>" is already declared in this block`, `parameter "<name>" is declared twice`), as redeclarations rather than hiding. Struct and enum members, field names and named arguments are looked up by no scope, so they hide nothing. A local named for the default name of a std package its file does not import is no clash, since that package is not in scope there.
- **No two meanings.** A top-level name of a package equal to a name its own file imports is refused at the declaration, and one equal to a name another file of the package imports is refused at that import, since a top-level name is the whole package's; so are two imports of one file that bind one name (§12.4). So the order decides nothing for a name that resolves at all, and a name means one thing wherever it is in scope.
- **Dotted names** resolve by their first segment, `a` in `a.b`, through the same levels: a local's field, a local definition's member, a top-level name's field or member, `shared.REPO` or the type `shared.Step` off a package, `kanban.move_to` off a plugin, `fs.read_file` off a std package.
- **Std names without their import.** Where nothing else binds it, a std package's default name still resolves, before the prelude, as §12.5's missing-import error: a function of `afkd`, `fs`, `git`, `env`, `time`, `int`, `float`, `bool`, `json`, `io`, `os`, `re`, `math`, `csv`, `net`, `path`, `str`, `rnd`, `fn` or `list`, a type such as `afkd.Run` or `webhook.Request`, and a kind such as `service(daily)` or `claude.agent(…)`. A file that imports the package under another name gets no such fallback. `int` and `float` resolve so only before a `.`: a bare one is the prelude's conversion, imported or not.
- A name that resolves nowhere is `unknown name "<name>"` (§1.4), whose hint names the nearest visible name, the plugin or package import that would bind it, or the packages that declare it: the user packages and plugins the file imports, then the std packages.

**Errors**

- `` `<name>` is already <what> ``, at the declaration, for a name that is in scope where it is declared: `` `shared` is already the package shared `` for a top-level name equal to a name its own file imports, `` `len` is already the prelude function len `` for a top-level name equal to a prelude function's. The note is `imported here (daemon.afk:1)` for an import and none for a prelude function. Hint: `give it another name`. `<what>` is `a local`, `a parameter`, `a loop variable`, `a local definition`, `a type parameter of <proc>`, `a top-level name of package <pkg>`, `the package <path>` (`the package std:str` for a std import, under any `as` name), `the plugin <install>`, `the prelude function <name>` or `the built-in jail unconfined`.
- `` `<name>` is already a top-level name of package <package> ``, at an import, for a name a file imports that another file of the package declares at the top level, with the note `declared here (apps/report.afk:1)`. Hint: `import it under another name: import "shared" as shared_pkg`, and the same for a plugin or a std package.
- `unknown name "<name>"`, with a hint naming the import it lacks: `package shared is not imported in this file: add import "shared"`, or `no plugin named kanban is imported in this file: add import "@acme/kanban"`. For a package naming itself it is `apps is this file's own package: use its names without the package`. For a name that ends several loaded packages' paths, the hint writes each import: `webapp is not imported in this file, and 2 packages end in it: add import "harbor/webapp" or import "wharf/webapp"`.
- `unknown name "<name>"`, for a bare name that some other package declares, with the packages that do as its hint, `<name> is in <path>: <call>`: `build is in apps: apps.build` for a proc of an imported package, `release is in @test/locker: locker.release` for an action or withable of an imported plugin, and `filter is in std:list: list.filter` for a function of a std package, imported or not, the call written under the name the file binds the package as, `lists.filter` under `import "std:list" as lists`. Where several packages declare it they are named in turn, the imported packages by their bound name, then the plugins by theirs, then the std packages: `contains is in std:str and std:list: str.contains or list.contains`. Only the packages the file imports are looked in, and the std packages whether it imports them or not. A name read off a namespace that does not exist, `svc.stop(…)`, is looked up as the member alone, in the std packages only: `stop is in afkd: afkd.stop`. A std namespace the file does not import, read bare where another package declares a function of its name, is reported the same way and not as the missing import of its namespace: `map(xs, f)` is `unknown name "map"` with the hint `map is in std:list: list.map`, and `lists.map` under `as lists`. Where the file imports the namespace, the error is `std namespace map is not a value` (§3.6), with that hint after its own.
- `package shared has no name "<name>"` (§3.6).
- `this file cannot name "main"`, for `main` read in a file of package main that declares none while another file does, with the note `a main is declared here (a.afk:3)`. Hint: `main is local to its file: move what it runs into a proc of its own, and call that`.
- `"<name>" is already declared` (§4.3).

### 12.7 Qualified identity

Every definition has a qualified identity: `<package>.<name>`, where `<package>` is the package's whole path from the config root, `harbor/webapp`, or a conf pack's leaf (§13.10), or the plain `<name>` in package main. A package's path holds no `.`, since every segment is a package name (§12.1), so an identity splits at its last `.` into its package and its name. A file's `main` of package main is `main~<escaped stem>` (§5.4), with every char of the file's stem other than a letter, a digit, `_` or `-` written as `~` and two hex digits per byte, so it holds no `.` and every identity still splits at its last `.`. A local definition's identity is hidden, `<owner>::<name>` (§5.4), and an instance copy adds its index, `develop.0` (§10.6).

| Use | Form | Example |
| --- | --- | --- |
| A reference from another package | `pkg.name`, under the importing file's name for the package | `shared.develop`, `webapp.build_service` |
| The CLI and `afk top` | the identity | `afk start selfdev.develop`, `afk start harbor/webapp.build_service` |
| The dashboard's group | the package's name, its whole path; main's services stand at the top level | group `selfdev`, group `harbor/webapp` |
| A run's directory | `runs/<identity>/<run id>/` | `runs/selfdev.develop/261017-055220-m/`, `runs/harbor/webapp.build_service/261017-055220-m/` |
| A worktree's branch | `afkd/run/<identity>/<token>` | `afkd/run/selfdev.develop/<token>`, `afkd/run/harbor/webapp.build_service/<token>` |

- One spelling everywhere: the identity is the run directory's name and the branch's segment exactly as written, and a package path nests both, below `runs/harbor/` and `afkd/run/harbor/`. `afk runs` lists each nested service by its identity.
- An identity never depends on an `as` name: a service of `clients/acme/` is `clients/acme.deploy` whatever a file imports its package as, and `import "wharf/webapp" as wharf_webapp` names no `wharf_webapp.build_service`.
- On a daemon that runs several configurations, a name is declared under its configuration, `develop/harbor/webapp.build_service`. The daemon keeps the configuration beside the name and never reads it back out of the name, whose `/` may be a package path's.
- A service of package main is never named like the first segment of a loaded package's path (§12.3).
- Names that differ only in case are an error (§1.4), so identities stay distinct on a file system that ignores case.

## 13. Plugins

A plugin is a program installed beside afkd that adds to the language: trigger and worker kinds, actions, withables, handle types, and enums and structs of its own. A file imports it by its install name and uses it under its leaf. How to write one, and every rule of its manifest, is [Writing an afkd plugin](../plugins.md).

| Shape | Imported | What it adds |
| --- | --- | --- |
| provider | yes | kinds, actions, withables, handle types, enums and structs, under its leaf |
| companion | never | nothing to code: it runs whenever it is installed, with the settings of its config file (§13.9) |
| conf pack | yes | a package of `.afk` files (§13.10) |

### 13.1 Importing a plugin

- `import "@scope/name"` imports the installed plugin of that install name (§12.4). An unscoped install gets the scope `@local`: a plugin installed as `inbox` is `@local/inbox`.
- **Per file.** The import makes the plugin's kinds, actions, withables, handle types, enums and structs usable in that file only, under its leaf or its `as` name (§13.2).
- **Installed, and proto 2.** A plugin that is not installed is an error at the import, whose hint offers the nearest one that is. A config reads a plugin from its `proto = 2` manifest. afkd refuses a manifest of any other protocol when it discovers the plugin, naming the manifest, so a config never sees that plugin.
- **Using a plugin the file does not import** is an unknown name, whose hint writes the import.
- **Companions are never imported.** Installing one is how it is switched on: every installed companion runs at startup and on a reload, with its config file's settings (§13.9), and uninstalling it stops it.
- A file that imports a plugin parses the same on every host. Whether the plugin is installed, and what it declares, is checked at load.

**Errors**

- `plugin "<install>" is not installed`. Hint: `did you mean import "@acme/kanban"?`, and always `` `afk plugins` lists what is installed; `afk install <source>` adds a plugin ``.
- `companion plugin "<install>" cannot be imported`. Hint: `a companion runs whenever it is installed; its settings live in plugins/@examples/web_ui.afk`.
- `unknown name "kanban"`, for a plugin the file does not import. Hint: `no plugin named kanban is imported in this file: add import "@acme/kanban"`, or `did you mean "kanban"? add import "@acme/kanban"` for a near miss. A kind gets the same hint (§7.1, §11.9).

### 13.2 Leaves and `as`

- A plugin's **leaf** is the last segment of its install name: `kanban` for `@acme/kanban`, `web_ui` for `@examples/web_ui`. A file uses the plugin under its leaf, or under its `as` name: beside `import "@acme/kanban" as board`, the file writes `service(board)`, `board.Card` and `board.move_to(…)`, and `kanban` names nothing there.
- A leaf is an identifier and not a reserved word; `afk install` refuses a plugin whose leaf is not. A leaf may be a std package's name, such as `git`.
- Several installed plugins may share a leaf, `@acme/kanban` and `@corp/kanban`. A file that imports two of them renames all but one with `as`.
- Within a file, a plugin's name, its leaf or its `as` name, is never also a package's or a std import's (§12.5). Renaming either import fixes it: `import "std:git" as std_git` or `import "@acme/git" as acme_git`.
- A plugin's identity is its install name, whatever a file imports it as.

**Errors**

- `two plugins imported in this file are both named <name>`, with the note `the first is here (daemon.afk:1)`. Hint: `rename all but one with as, as in import "@acme/kanban" as acme_kanban`.
- `plugin name "<name>" is also a package imported in this file`, with the note `the package import is here (daemon.afk:1)`. Hint: `import one of them under another name: import "@acme/tools" as acme_tools or import "tools" as tools_pkg`.
- `"<name>" is also a plugin imported in this file`, at a std import of that name (§12.5).
- `"<word>" is a reserved word and cannot be a name`, at an import whose leaf or `as` name is one (§1.6).

### 13.3 What a plugin provides

A provider's manifest declares, with types, everything a config can name of it:

| Provides | Referenced as | Example | Section |
| --- | --- | --- | --- |
| its main kind, if it marks one | `service(<leaf>)` or `<leaf>.agent(…)` | `service(kanban)`, `echoer.agent(…)` | §11.9, §7.1 |
| every other kind | `service(<leaf>.<kind>)` or `<leaf>.<kind>_agent(…)` | `service(kanban.pr)`, `kanban.fast_agent(…)` | §13.4 |
| a worker kind's agent type, and its reply type when it declares reply fields | `<leaf>.Agent` and `<leaf>.Reply` for the main kind, `<leaf>.<Kind>_Agent` and `<leaf>.<Kind>_Reply` for another | `echoer.Agent`, `echoer.Reply`, `kanban.Fast_Agent` | §7.4 |
| actions | `<leaf>.<action>(args)`, returning a `result[nil, <leaf>.Error]`, or a `result` of the type its `returns` names: a handle type or a list of one, or any type a parameter takes but `enum` | `kanban.move_to(card, "Review", at=Top)` | §13.5 |
| withables | `with <leaf>.<name>(args) { … }` | `with kanban.lock(card) { … }` | §13.8 |
| handle types | `<leaf>.<Type>` | `kanban.Card` | §13.7 |
| enums | `<leaf>.<Enum>`, a member `Member` in code where its type is known and `<leaf>.<Enum>.<Member>` elsewhere, the bare word in a setting | `desk.Priority`, `desk.Priority.Urgent`, `min_priority Urgent` | §2.4, §5.3 |
| structs | `<leaf>.<Struct>`, built `<leaf>.<Struct>{ … }` with its fields' defaults | `helpdesk.Account{ token: KEY }` | §2.5 |
| its error type | `<leaf>.Error`, which its actions return and its worker kinds' calls give as their `Err` | `kanban.Error` | §2.9 |
| skills | a skill name under the install name | `@local/inbox/triage` | §7.2 |
| hooks | slots of a service of its trigger kind | `on_claim proc(card) { … }` | §11.9 |

The manifest's tables, whose full rules are the plugin guide's [A proto 2 manifest](../plugins.md#a-proto-2-manifest):

| Table | Declares |
| --- | --- |
| `[[kind]]` | a kind: its `name`, its `role`, `trigger` or `worker`, `main = true` on at most one kind, and `claims = true` on a trigger that claims one item per run |
| `[[kind.setting]]` | a setting of the kind's services or agents, with its type, and its words, jitter, default or `required` |
| `[[kind.slot]]` | a trigger kind's run slot, when it runs and what it is passed, the plugin's own enums and structs among it |
| `[[kind.reply]]` | a worker kind's reply field beyond `value`, and never `duration`, `error`, `ok` or `text` |
| `[[action]]` | an action, its parameters, and the type it returns, if any: a handle type, optional or a list of one, or any type a parameter takes but `enum` |
| `[[withable]]` | a withable and its parameters |
| `[[handle]]` | a handle type and its fields |
| `[[enum]]` | an enum: its `name` cased as a type (§1.5) and its `values`, the members, in `Ada_Case` |
| `[[struct]]`, `[[struct.field]]` | a struct and each of its fields: `name`, `type`, an optional `default`, and `secret = true` on a `str` it holds a credential in |
| `[config]` | a companion's or provider's config file schema |

- **One namespace.** A plugin's kinds, actions, withables, handle types, enums and structs share its leaf's namespace, and install refuses a manifest where two of them share a name. An action or a withable may not take a name afkd gives a call: `session`, `agent`, or `<kind>_agent` for a worker kind (§7.1, §7.5).
- **afkd provides the rest.** `<leaf>.Error` exists for every provider, and each worker kind's agent type, and its reply type when the kind declares reply fields, though no manifest declares them. A handle type may not take the agent or reply type's name of any worker kind, whether or not it declares reply fields. `id` and `key` are fields of every handle.
- A member the manifest does not declare is a load error that names what it does declare.
- **Secrets.** A struct's `secret` field holds a credential. afkd shows its value as `***` in every log line, the run's trace, `afk top` and every error, a failed call's included, from the moment it enters the field, however it enters: a literal, a constant, an assignment, or a value the plugin hands over. Each form afkd writes it in is masked too, shell-quoted in a `$` line and escaped in the JSON a plugin is sent, so a `'`, a `"` or a `\` in it shows nothing. A secret a run registers is that run's alone. The command or plugin it is passed to still gets the real value. A string code derives from it, `str.upper(account.token)`, is a new value and is not masked.
- **Types.** A manifest types a setting, a parameter, what an action returns, a handle field or a reply field by the plugin guide's grammar ([A proto 2 manifest](../plugins.md#a-proto-2-manifest)): `int`, `float`, `bool`, `str`, `duration`, `time`, `enum`, `list[T]`, a list of lists included, `list[list[Button]]`, or `map[str, T]`, a map keyed by `str` alone, a handle type's name on a parameter, `afkd.Run` or `afkd.Run?` on an action's or withable's parameter (§13.5), or one of its own enums or structs, each optional by one trailing `?`, `int?`, and each where it can stand: an enum anywhere, a `map` of one included, and a struct in a kind's setting, a parameter, a slot's value, what an action returns, a handle's or another struct's field and a reply field that holds no secret at any depth, never in a `map` or in the plugin's settings file. A struct may hold another and itself, behind a `?` or a list, and may be declared after the struct that holds it; a struct that reaches itself with no `?` or `list` on the way, and a `default` on a field that holds a struct, are refused. A `time` is a `time.Time` in code, crosses the wire as unix milliseconds read to the whole second, and is never a setting's, since a setting is read at load. A `T?` is `T` or `nil`, which crosses as JSON `null`; a `T?` struct field with no default may be left out of a literal and is then `nil`; a `T?` parameter passed `nil` is sent as `null`, while a named-only one left out is not sent at all; and a value of type `T` sent as `null` is malformed. A `string` type, `list[string]` and `map[str, string]` included, is refused by `afk install` and `afk update`, and an installed one is a load fault at its manifest, as a `[[value]]` table is (§13.6). So is a type written with `List` or `Map`, which are `list` and `map`.

The plugin guide's `@local/helpdesk` declares the enum `Priority`, the struct `Account`, whose `token` is secret and whose `base_url` has a default, and the action `open`, which returns a `Ticket` whose `priority` is a `Priority` ([Enums and structs of your own](../plugins.md#enums-and-structs-of-your-own)):

```afk
import "std:env"
import "std:list"
import "std:str"
import "svc:interval"

import "@local/helpdesk"

ACCOUNT :: helpdesk.Account{ token: env.get("DESK_TOKEN") ?? fail("DESK_TOKEN is unset") }
LOUD    :: [helpdesk.Priority.Urgent, helpdesk.Priority.High]

watch :: service(interval) {
  every 15m

  on_run proc(_run) {
    mut eu := ACCOUNT
    eu.base_url = "https://eu.desk.example.com"
    match helpdesk.open(eu, "disk full on build-03 — ディスク") {
      Ok(ticket) => {
        if LOUD |> list.contains(ticket.priority) && ticket.priority != Low {
          $ echo #{ticket.title} is #{str.from_enum(ticket.priority)} at #{eu.base_url}
        }
      }
      Err(e) => fail("helpdesk.open: #{e.message}")
    }
  }
}
```

`ACCOUNT.base_url` is `https://desk.example.com`, the manifest's default, and its `token` is `***` wherever afkd prints it.

**Errors**

- ``Plugin manifest <path>: declares setting `team` on kind `issue` with type `string`; a type is int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write `str` ``, at the manifest, the refusal a misspelt type gets with the type it means written after. `afk install` prints the same after the staged manifest's path. For a handle's field it is ``… declares field `title` on handle `Issue` with type `string`; …``. A list's fix is `` write `list[str]` ``, and a map's `` write `map[str, str]` ``.
- ``Plugin manifest <path>: declares action `send` returning type `Mesage`; a type is int, float, bool, str, duration, time, list[T], map[str, T], T? or a handle type it declares (Message)``, at the manifest, for a `returns` that names no type, a misspelt handle type included: the fault every other type a manifest writes gives, naming every type the plugin declares, its handle types among them, `or a type it declares (Account, Priority, Ticket)` for a plugin that declares enums or structs, and none for one that declares no type. A list of one is ``declares action `issues` returning type `list[Isue]`; a type is int, float, bool, str, duration, time, list[T], map[str, T], T? or a handle type it declares (Issue)``. A `[[withable]]` with a `returns` is ``declares withable `lock` with `returns`; only an action returns a handle``.
- ``Plugin manifest <path>: declares field `owner` on struct `Workspace` with type `Issue`, a handle type; a struct's field is never a handle``, and a `map` of a struct ``… with type `map[str, Workspace]`; a map's values are scalars or an enum's members``. A handle's or a struct's field may be a struct, itself included behind a `?` or a list.
- ``Plugin manifest <path>: declares struct `Node` that reaches itself through `next` with no `?` or `list` on the way; no finite value of it exists: make a field of the cycle `T?` or `list[T]` ``, at the manifest, for a struct that holds itself, by itself or through others, with nothing optional or listed on the way. A struct field that holds a struct takes no `default`: ``declares field `owner` on struct `Workspace` with a `default`, but its type `Account` holds a struct; a field that holds a struct has no default, and an optional one is `nil` when a literal leaves it out``.
- ``Plugin manifest <path>: declares field `watch` on struct `Workspace` with `secret`, but its type is not `str`; only a str field is secret``.
- ``Plugin manifest <path>: declares enum `Priority` with no `values`; an enum lists its members``, and ``declares struct `Workspace` with no `[[struct.field]]`; a struct declares its fields``. An enum's, a struct's or a handle type's name not cased as a type (§1.5), as in ``declares enum `status`, which is not cased as a type; a type's name starts with a capital and holds a small letter: name it `Status` ``, an enum's member not in `Ada_Case`, as in ``declares member `in_review` on enum `Status`, which is not Ada_Case; name it `In_Review` ``, a field not in `lower_snake`, a member or a field that is a keyword, a member or field listed twice, an `enum` setting's, parameter's or field's word not in `Ada_Case`, as in ``declares setting `tier` on kind `deep` with enum word `large`, which is not Ada_Case; name it `Large` ``, and an enum and a struct of one name, ``declares `Priority` as both an enum and a struct; a plugin's kinds, actions, withables, handle types, enums and structs share one namespace``, are refused alike.
- ``Plugin manifest <path>: declares setting `labels` on kind `issue` with type `List[str]`; a type is int, float, bool, str, duration, enum, list[T], map[str, T] or T?; write `list[str]` ``, at the manifest, and `afk install` prints the same after the staged manifest's path. A map's fix is `` write `map[str, str]` ``. The fix writes the whole type in the language's own words. Anywhere but a setting the list names `time` too, ``a type is int, float, bool, str, duration, time, enum, list[T], map[str, T] or T?``.
- ``Plugin manifest <path>: declares field `estimate` on handle `Issue` with type `int??`; a type is optional once: write `int?` ``.
- ``Plugin manifest <path>: declares setting `labels` on kind `issue` with type `map[str]`; a map's type names its key and its value: write `map[str, str]` ``, and ``… with type `map[int, str]`; a plugin's map is keyed by str: write `map[str, str]` `` for another key.
- ``Plugin manifest <path>: declares setting `since` on kind `issue` with type `time`; a setting is read at load, when no time.Time exists``, and for a struct holding one ``… with type `Window?`, whose field `start` holds a time; …``.
- ``Plugin manifest <path>: declares parameter `issue` on slot `on_run` on kind `issue` with type `Issue?`; afkd always passes a slot its run, its outcome and its item, so none of them is optional``, and the same for `afkd.Run?` and `afkd.Outcome?`.
- ``Plugin manifest <path>: declares run parameter `run` on action `note` with a `default`; a run parameter takes no `default` or `values`: its argument is the run its slot was passed``, and ``… with `values`; …`` for one that lists `values`. `afkd.Run` anywhere but an action's or withable's parameter, a setting, a field or a `returns`, gets the fault a type the manifest does not know gets, ``declares setting `run` on kind `issue` with type `afkd.Run`; a type is int, float, bool, str, duration, enum, list[T], map[str, T] or T?``.

### 13.4 Kinds

- A plugin's **main kind** is written as the bare leaf, `service(kanban)`, and an agent of its main worker kind is made by `echoer.agent(…)`; neither is spelt out. Every other kind, and every kind of a plugin that marks none main, is `<leaf>.<kind>` for a service, `service(kanban.pr)`, and `<leaf>.<kind>_agent(…)` for an agent, `kanban.fast_agent(…)`.
- A **trigger kind** is a service's kind (§11.9). Its manifest declares its settings and its run slots, and whether it claims work. A claiming kind also takes `every` and `max_attempts`, which afkd reads itself.
- A **worker kind** is an agent's kind (§7.1). Its manifest declares its settings, beside `timeout`, `skills` and `session`, which every kind has (§7.2), and its reply's extra fields (§7.4). A plugin worker kind has no sessions (§7.5).
- A plugin the file imports under a kind's name wins over that compiled-in kind where the file does not import the kind's std package (§11.1).

```afk
import "@local/echoer"

counter :: agent(echoer) {
  timeout 5m
  model   "small — 小"
}

count_words :: proc(text: str) -> int {
  match ask counter(text) {
    Ok(reply) => reply.words
    Err(e) => fail("echoer: #{e.message}")
  }
}
```

**Errors**

- `kanban.card is the main kind of plugin kanban`. Hint: `write service(kanban)`. For an agent, `echoer.echoer_agent is the main kind of plugin echoer`, hint `write echoer.agent(…)`.
- `plugin kanban marks no main agent kind`, and `marks no main service kind`. Hint: `name one of its kinds: kanban.fast_agent(…)`, or `service(kanban.pr)`.
- `kanban.fast is an agent kind, not a service kind`. Hint: `declare an agent of it: agent(kanban.fast)`. And `kanban.pr_agent is a service kind, not an agent kind`, hint `declare a service of it: service(kanban.pr)`.
- `unknown service kind "kanban.prs"`, and `unknown agent kind "kanban.fsat_agent"`. Hint: `did you mean "kanban.pr"?`, and `did you mean "kanban.fast_agent"?`.
- `plugin echoer has no sessions` (§7.5).

### 13.5 Actions

```text
action_call = identifier '.' identifier '(' [ args ] ')'      (§3.7)
```

An action is a verb a plugin performs for code: `kanban.move_to(card, "In Progress", at=Top)`.

- **Typed at load.** An action binds against its manifest's parameters as a std call binds against its signature (§3.7): positionally in order, `~` parameters by name, defaults filled in. An enum parameter takes a bare member (§2.4), and an action takes each handle it acts on, in any parameter (§13.7).
- **It may take the run it is called in.** A parameter the manifest types `afkd.Run` or `afkd.Run?` takes the run its slot was passed, `notes.note("deployed", run=run)`, or a proc's `afkd.Run` parameter that a slot passed on; `afkd.Run?` takes `nil` too. It follows a parameter's rules (§3.7), positional or named-only, and has no default. It crosses as the four facts that name the run, `{"machine":…,"service":…,"instance":…,"id":…}`, `instance` a string, as `run.instance` holds it; the run's `scratch_dir` is a path on this machine and stays here. `nil` is sent as `null`, and a named-only one left out is not sent. A withable's parameter takes it the same way (§13.8).
- **It returns a `result[nil, <leaf>.Error]`:** `Ok()` when the plugin did it, and otherwise `Err` of an error whose `message` is the plugin's reason, or `the plugin refused the action` when it gives none. It never fails the run by itself (§4.13), and one standing alone is §4.2's warning.
- **An action that makes something returns it.** One whose `[[action]]` names a handle type of its manifest as its `returns` gives `result[<leaf>.<Handle>, <leaf>.Error]` (§4.14): `Ok` of the handle the plugin made, `Err` of its refusal. The handle is of the type the plugin's trigger kinds pass a hook (§13.7), so an action that takes one takes a handle the plugin made and one a service was passed alike. One whose `returns` names a list of a handle type, `returns = "list[Issue]"`, gives `result[list[<leaf>.<Handle>], <leaf>.Error]`, `Ok` of the handles the plugin read, in its order; one element that does not fit its type makes the whole reply malformed, a false result.
- **An action may return a value.** One whose `returns` names any type a parameter takes but `enum`, a scalar, a `time`, a `list[…]`, a `map[str, …]` or one of the plugin's own enums or structs, each optional by a `?`, gives a `result` of it, `result[list[str], helpdesk.Error]` or `result[helpdesk.Account, helpdesk.Error]`: `Ok` of the value the plugin's reply carries, read as an argument of that type is sent. A reply whose value is of another type, or an ok one with none where the type is not optional, is the call's `Err`, ``it answered `files` with a `value` of [3], and its manifest says it returns a list[str]``; a `null` or absent value is `nil` for a `T?`.
- **Which child runs it.** In a service of the plugin's own trigger kind, from any of its slots and the procs they call, the call goes to the plugin child the service is running, which runs it unconfined. Anywhere else, afkd starts the plugin for that one call, under the calling code's `work_dir`, `env` and jail, as a command would run, sends it the plugin's own settings file (§13.9) and the plugin's state directory, which its jail lets it write, and ends it after the reply.
- **Bounded.** afkd waits 600 seconds for a reply; a missed one is the call's error, and a trigger child that misses one is restarted.
- **A child that dies says why.** When a child afkd started for a call or a scope ends before it answers, the error gives how it ended and the last lines it wrote to stderr, secrets masked as in the run's other output, as in `it exited with status 1: bwrap: execvp …: No such file or directory`.
- **Never retried by afkd.** A retry is the plugin's to make.
- An action is called, never read as a value (§6.4).
- **`session` is afkd's.** `<leaf>.session(…)` is the call that makes a session (§7.5), so a manifest that names an action `session` is refused, as §13.6 says of a refused manifest: ``declares action `session`, which afkd provides as the call that makes a session; name the action otherwise``.

```afk
import "std:env"
import "svc:interval"

import "@local/inbox"

QUEUE :: "#{env.get("HOME") ?? "/root"}/inbox/queue"

digest :: service(interval) {
  every 1h

  work_dir QUEUE

  on_run proc(run) {
    match inbox.note("digest ran in #{run.id} — 要約", labels=["digest", "日次"]) {
      Ok() => {}
      Err(err) => fail("inbox.note: #{err.message}")
    }
  }
}
```

`digest` is not a service of the `inbox` kind, so each run's `note` starts the plugin for that one call, in `QUEUE`.

The plugin guide's `@local/telegram` returns the message `send` sent, which `edit` later changes ([An action that returns a handle](../plugins.md#an-action-that-returns-a-handle)):

```afk
import "svc:interval"

import "@local/telegram"

nightly :: service(interval) {
  every 24h

  on_run proc(run) {
    match telegram.send("-100", "nightly #{run.id} — ビルド started") {
      Ok(msg) => {
        $ make nightly
        match telegram.edit(msg, "#{msg.body}, done ✓") {
          Ok() => {}
          Err(edited) => fail("telegram.edit: #{edited.message}")
        }
      }
      Err(e) => fail("telegram.send: #{e.message}")
    }
  }
}
```

`msg` is a `telegram.Message`, and `msg.body` is the body the plugin's reply gave it.

**Errors**

- `plugin kanban has no action "<name>"`. Hint: `did you mean "comment"?`, or `its actions are add_label, add_member, comment or move_to`.
- `kanban.comment is an action of plugin kanban, not a value`. Hint: `call it: kanban.comment(…)`.
- The errors of binding the arguments are §3.7's, as in `expected str, found int`, with the note `parameter name of locker.release takes a str`. A run parameter passed anything but a run is `expected afkd.Run?, found str`, note `parameter run of notes.note takes an afkd.Run?`.
- `unknown name "<word>"`, for a bare word as an enum argument (§2.4).
- `the result[nil, kanban.Error] that kanban.comment returns is never used` (§4.2), a load error, hint `match it, as in match kanban.comment(…) { Ok() => { }; Err(e) => fail(e.message) }, or drop it with _ = kanban.comment(…)`. For an action that returns a handle it is `the result[telegram.Message, telegram.Error] that telegram.send returns is never used`, hint `match it, as in match telegram.send(…) { Ok(v) => …; Err(e) => fail(e.message) }, or drop it with _ = telegram.send(…)`.
- `result[telegram.Message, telegram.Error] values cannot be compared`, for a returning action's call compared with `nil`. Hint: `read a result with match, or drop the error where it shows: ok(telegram.send(…)) ?? …`, the call as written.
- Fails the run when the plugin's answer does not fit the call: an action the running plugin does not declare, or an argument it cannot take.

### 13.6 Values

A plugin exposes no values but its enums' members, `desk.Priority.Urgent` (§2.4): `<leaf>.<name>` read as a value is a load error, whatever the manifest holds, and so is one of its enums or structs, which are types. What a config needs from the plugin's side is an action parameter's default, `kanban.add_member(card)`, whose `member` defaults to `"me"`, or an action that takes no argument. Anything else is the config's own: a constant, or `env.get(…)`.

A manifest that still declares `[[value]]` tables is refused by `afk install` and `afk update`, and an installed one is a load fault at its manifest, so `afk validate` and daemon start refuse it too.

**Errors**

- `plugin kanban has no value "<name>": plugins expose no values`. Hint: `pass it in yourself: a constant of your own, or env.get("KANBAN_ME")`. Where the read fills a parameter that has a default, the hint is `leave the argument out: member defaults to "me"`.
- `plugin kanban is not a value`, for the plugin's name alone (§3.6).
- ``Plugin manifest <path>: declares `[[value]]` `me`, but plugins expose no values; give "myself" as an action parameter's `default`, or as an action that takes no argument``, at the manifest.

### 13.7 Handle types

A handle is an item a plugin hands over, such as a tracker's card, typed `<leaf>.<Type>` (§2.10). The manifest declares each handle type and its fields; every handle also has `id` and `key`.

- A handle reaches code as a slot's parameter, when a claiming trigger passes the claimed item (§11.9), or from code that passes one along. No literal builds one.
- An action or withable takes each item it acts on as an argument: `kanban.move_to(card, "Review")` acts on `card`, never on an implied current item. A handle parameter may sit anywhere, after a value that is no handle, positional or named-only, and one action may take handles of several types. It follows a parameter's rules (§3.7): a positional one is required, a named-only one may be optional, and none has a default. An absent one is left out of the plugin's request.
- Passing a handle of another type, or of another plugin, is a load error, whichever parameter takes it.
- A field may be one of the plugin's own enums (§2.4), a list of it or a map of it, `ticket.priority`, read and compared as any value of it, `ticket.priority == Urgent`. A member the plugin sends that its enum lacks is a malformed reply. A field may be one of the plugin's structs too, which holds others and itself behind a `?` or a list: `update.message.chat.id` is read down the fields, and an optional one is read as a local that is checked first, since a field is never read through a `T?` (§2.6), `reply := update.message.reply_to_message`, then `if reply != nil { … reply.text ?? "" … }`. Optional chaining is out of scope here and may follow.

The plugin guide's `@local/tracker` lists issues and orders them, passing a listed issue as a later positional and as a named-only argument ([A handle in any parameter](../plugins.md#a-handle-in-any-parameter)):

```afk
import "std:list"
import "svc:interval"

import "@local/tracker"

order :: service(interval) {
  every 1h

  on_run proc(_run) {
    issues := tracker.issues("ENG", "Todo — 未着手") |> ok ?? fail("tracker.issues failed")
    if len(issues) < 2 { return }
    lead := issues[0] ?? fail("no lead issue")
    for issue in issues |> list.slice(1) {
      _ = tracker.relate("ENG", issue, Blocked_By, lead)
      _ = tracker.move_to("ENG", issue, "Next", after=lead)
    }
  }
}
```

`issues` is a `list[tracker.Issue]`, so `lead` passes as `relate`'s `other` and as `move_to`'s `after`.

**Errors**

- `plugin kanban has no handle type "<name>"`. Hint: `did you mean "kanban.Card"?`. For a plugin that declares enums or structs it is `plugin desk has no type "<name>"`, whose hint names the nearest of all its types.
- The other errors are §2.10's.

### 13.8 Withables

```text
with_stmt = 'with' identifier '.' identifier '(' [ args ] ')' block     (§4.12)
```

A plugin may declare withables, `[[withable]]` tables, which a file that imports it enters with `with`, as it enters the std ones (§4.12). For a plugin `@acme/kanban` that declares a withable `lock`:

```text
with kanban.lock(card) {
  $ ./deploy.sh #{card.key}
}
```

- A withable is named under the plugin's leaf, as an action is, and its name is no action's.
- At load, a withable's call is typed as an action's is (§13.5): its arguments are bound against the manifest's `[[withable.param]]`s, positional and `~` parameters, defaults and handle parameters included. It returns an `afkd.Scope`, so a call of it anywhere but directly after `with` is an error, as a std withable's is (§4.12).
- **Setup and teardown are the plugin's.** afkd asks the plugin to set the scope up before the block's first statement, and to tear it down after its last, however the block ends, as §4.12 lists the ways. Nested scopes unwind innermost first.
- **Which child.** The route an action takes (§13.5): in a service of the plugin's own trigger kind, the plugin child the service is running; anywhere else, a child afkd starts for the scope, under the calling code's `work_dir`, `env` and jail, which lives for the whole block and is ended after its teardown.
- **Bounded.** afkd waits 600 seconds for each of the two replies.
- **A refused setup fails the run** at the `with`, and the block does not run.
- **A refused teardown is logged**, and the run's outcome stands.

**Errors**

- `plugin kanban has no action "<name>"`, for a name the manifest declares as neither (§13.5).
- `with takes an afkd.Scope, found result[nil, kanban.Error]`, for an action after `with` (§4.12).
- The errors of binding the arguments are §3.7's, as in `missing argument card of kanban.lock`, or `expected kanban.Card, found afkd.Run` with the note `parameter card of kanban.lock takes a kanban.Card`.
- `an afkd.Scope is valid only directly after with`, for a call of it outside `with`. Hint: `enter it: with kanban.lock(card) { … }` (§4.12).
- Fails the run, at the `with`: `@acme/kanban.lock: <the plugin's error>`, or `@acme/kanban.lock: the plugin refused to set the scope up` when it gives none.
- Logged, the run's outcome unchanged: `@acme/kanban.lock teardown: <the plugin's error>`, or `@acme/kanban.lock teardown: the plugin refused to tear the scope down` when it gives none.

### 13.9 Plugin config files

A companion or a provider reads its settings from a config file of its own:

<!-- validate: companion -->
```afk
// ~/.config/afkd/plugins/@examples/web_ui.afk
port      8770
log_lines 500
```

- **Where.** The file is named by the plugin's install name and sits beside its install directory: `plugins/@examples/web_ui.afk` next to `plugins/@examples/web_ui/`, never inside it, since `afk update` replaces that directory. Two plugins that share a leaf never share a file. A configuration a joined machine runs reads the file among its own files, `plugins/@examples/web_ui.afk` from its root, and never the machine's.
- **Settings only.** It holds `key value` settings and nothing else: no imports, no declarations, no code. A value is a literal, `nil` where the key's type is a `T?`, or `env.get("NAME")` with a `??` fallback where the key takes a `str`, read without an import (§12.5). The fallback is a literal, or a `fail(…)` that fails the load when the variable is unset, for a value the plugin cannot do without: `token env.get("WEB_UI_TOKEN") ?? fail("WEB_UI_TOKEN is unset")` (§5.2). A key of an enum takes its member as the bare word, `theme Dark`, as a setting does (§5.3).
- **Checked.** afkd checks it against the `[config]` schema of the plugin's manifest, with the errors of §5.3, and hands the plugin the result: a companion at start and on every reload, a provider in each request that starts it for one action or withable (§13.5, §13.8). A reload's changed file reaches a provider's next call. A key written `nil` reaches the plugin as `null`, its default not filled in; a key left out takes its default, or is not sent when it has none.
- **No file** means the manifest's defaults, and the companion still runs. A required key missing, in the file or with no file at all, is an error.
- **Ignored files.** A file for a plugin that is not installed, for a conf pack, or for a companion or provider with no config schema, is a warning, and nothing reads it.
- A reload picks up an install, an uninstall or a changed file.

**Errors**

- `a settings file has no imports`. Hint: `a plugin's config file holds settings only`.
- `a settings file declares nothing`. Hint: `` write `key value` ``.
- `a settings file holds no code`. Hint: `` code lives in the config tree's services; this file takes `key value` settings ``.
- `a settings file value is a literal or env.get(…)`. Hint: `write the value itself, or env.get("NAME") ?? … to read it from the environment`.
- `failed at load: WEB_UI_TOKEN is unset`, at a `fail(…)` on the right of `??` whose variable is unset, with its message, `failed` for a bare `fail()`. Hint: `the fail(…) after ?? runs when the left side is nil at load; set what the left side reads, or give ?? a value to fall back on`.
- `unknown setting "<key>" for plugin @examples/web_ui`. Hint: `did you mean "port"?`.
- `expected int, found str`, with the note `setting "port" takes an int`. Hint: `write 8080 without quotes`.
- `expected int, found nil`, for `nil` where the key's type is not a `T?`. Hint: `only an int? holds nil; an int never does`.
- `nil has no type here`, for a `nil` that is not a key's value, as one interpolated into a string. Hint: `nil is a value only of a key whose type is a T?`.
- `missing required setting "<key>" for plugin @examples/web_ui`, in the file, and `missing required setting "<key>" for plugin @examples/web_ui, which has no config file`, at the entry file, when there is none. Hint: `create plugins/@examples/web_ui.afk and set token there`.
- Warning: `no plugin @acme/notes is installed, so this file is ignored`. Hint: `install the plugin, or delete the file`.
- Warning: `@local/notes is a conf pack, which reads no config file, so this file is ignored`. Hint: `its settings are its own config files`.
- Warning: `plugin @local/quiet has no config schema, so this file is ignored`. Hint: `delete the file, or check the plugin's docs for where its settings go`.

### 13.10 Conf packs

A conf pack is a plugin with `shape = "conf-pack"`: no executable, only `.afk` files, and optionally skills. Imported like any plugin, it makes a package available, the pack's definitions:

```text
~/.config/afkd/plugins/@local/notes/
  afkd-plugin.toml    shape = "conf-pack": read, never run
  agents.afk          a file of package notes
  services.afk        another

import "@local/notes"   in a file of the config: notes.triage is the pack's agent triage
```

- **A package.** A pack's package is the `.afk` files directly in its install directory, and its name is the pack's leaf, where a tree package's is its whole path (§12.1). Its subdirectories are not read.
- **Only through the plugin import.** A package path never names `plugins/` (§12.4). Importing a pack loads it, its services included, and its definitions are reached under the leaf or `as` name: `notes.triage`.
- **Its identity is its leaf's.** A pack's definitions are `notes.triage` whatever name a file imports the pack under (§12.7).
- **One name, one package.** A pack's package joins §12.3's rule across the tree's packages and every imported pack: a pack whose leaf a directory directly under the config root, or another pack, already has is an error at the later import. A directory deeper down, `jobs/notes`, is package `jobs/notes` and clashes with no pack. A pack whose leaf is `main` cannot be imported.
- **No config file.** A pack runs nothing, and a `plugins/@scope/name.afk` for it is a warning (§13.9).

**Errors**

- `two packages named "<name>": tools/ and plugins/@local/tools/`, with the notes `tools/ is loaded first (daemon.afk:1)` and `"@local/tools" is a conf pack, and its package is its leaf`. Hint: `a conf pack's package is named by its leaf, as a directory at the config root is, and no two loaded packages may share a name: rename the directory`, or `two conf packs sharing a leaf cannot both be imported`.
- `two packages named "main": ./ and plugins/@local/main/`, with the note `./ is package main, the entry file's directory`. Hint: `a conf pack whose leaf is main cannot be imported`.

## 14. Standard library

The prelude is built in. Everything else is the runtime's own package, `afkd`, or a std package of the `std`, `svc` or `ai` collection, imported in each file that uses it under its default or `as` name (§12.5). In every signature here, `~` marks a named-only parameter (§6.2), and a default is written as a parameter's is.

### 14.1 The std packages

| Package | Binds | Provides | Section |
| --- | --- | --- | --- |
| the prelude | nothing: built in | `sh`, `exec`, `len`, `int`, `float`, `fail` | §14.2 |
| `afkd` | `afkd` | the runtime's types, the running daemon: its services, itself and its lanes, and whether a stop is draining the run | §2.8, §14.6, §14.7 |
| `std:fs` | `fs` | files and directories, and their checksums | §14.3, §14.13 |
| `std:git` | `git` | the repository: reading it, committing, rebasing, pushing, cloning, and worktrees | §14.4 |
| `std:env` | `env` | the environment of the process the code runs in, the daemon's or a jail's, and overlays for child processes | §14.5 |
| `std:time` | `time` | the clock, waiting, and dates: formatting, parsing, arithmetic and a time as text | §14.8 |
| `std:int` | `int` | text to an `int`, and an `int` to text | §14.9 |
| `std:float` | `float` | text to a `float`, and a `float` to text | §14.9 |
| `std:bool` | `bool` | text to a `bool`, a `bool` to text, and a flag read leniently | §14.9 |
| `std:duration` | `duration` | a duration to text | §14.27 |
| `std:json` | `json` | values out of JSON text, and JSON text of values | §14.10 |
| `std:io` | `io` | the terminal: reading a line, printing | §14.11 |
| `std:os` | `os` | the host: its platform, its name and the programs on its `PATH` | §14.12 |
| `std:re` | `re` | text: matching and replacing by regular expression | §14.14 |
| `std:math` | `math` | numbers: rounding, absolute values, powers, and a list's least, greatest and total | §14.15 |
| `std:csv` | `csv` | text: comma-separated values, read and written | §14.16 |
| `std:net` | `net` | the network: requests to HTTP APIs | §14.17 |
| `std:path` | `path` | paths: joining and taking apart, the absolute path and the home directory | §14.18 |
| `std:str` | `str` | text: splitting, joining, trimming, replacing, searching, cutting, changing case, hashing and the name of an enum member | §14.19, §14.13 |
| `std:rnd` | `rnd` | randomness: a whole number in a range, a fraction and a version 4 UUID | §14.20 |
| `std:fn` | `fn` | procs: composing two and setting some of one's parameters | §14.21 |
| `std:list` | `list` | lists: adding an item to a variable's list, joining two lists, finding an item, sorting, reversing, removing repeats and cutting, and calling a proc on each item to map, filter, test, find and sort by a key | §14.24 |
| `std:map` | `map` | maps: their keys and values, whether one holds a key, and removing a key from a variable's map | §14.25 |
| `std:result` | `result` | results: whether one is an Ok or an Err | §14.26 |
| `std:test` | `test` | tests: faking the commands a test reaches | §14.28 |
| `svc:interval`, `svc:daily`, `svc:hourly`, `svc:monthly`, `svc:manual`, `svc:fswatch`, `svc:webhook` | the kind's name | a service kind each | §14.22 |
| `ai:claude`, `ai:codex` | `claude`, `codex` | an agent kind each, its types and `session` | §14.23 |

- **`afk doc` shows these names.** `afk doc list` prints a package's names, each as its signature with the first line of its doc under it, in the order this chapter lists them, and `afk doc list map` prints one name in full: the signature, the doc, each parameter, what it returns, its error and its faults. A package is named by its whole name, `std:list`, `svc:manual`, `ai:claude`, or by the part after the `:` that only it has, `list`; a service kind shows what it runs on (§11.1) and each setting with its type, default and notes (§11.2–§11.8). The text is this chapter's, and the config's own packages and the installed plugins' are shown the same way.
- **Paths are relative to the current directory**: the service's `work_dir`, or the worktree inside `with git.worktree(…)` (§17.3). An `fs.Error`'s `path` is the path as the call was given it.
- **No call fails the run by itself** (§4.13). A function that can fail returns a result of its package's error, `Ok` when it worked, and one that runs a program a `result[afkd.Process_Result, afkd.Process_Error]`. The few faults that do fail the run are listed with their functions.
- **Calls at load.** A function whose row says `yes` under At load also runs in a constant, a setting, a parameter's default and a proc one of them calls (§5.2), computing what it computes in a run. `path.home`, `path.abs`, the clock, files, the shell and the network do not.
- The functions are called, never read as values (§6.4), but `int.to_str`, `float.to_str` and `bool.to_str`, which are also values of type `proc(n: int) -> str`, `proc(x: float) -> str` and `proc(b: bool) -> str` (§2.7, §14.9).

### 14.2 Prelude

| Signature | Does | At load |
| --- | --- | --- |
| `sh(cmd: str, ~timeout := 10m, ~detached := false, ~capture := true, ~cwd := ".", ~env: map[str, str] = { }) -> result[afkd.Process_Result, afkd.Process_Error]` | runs `cmd` in the shell, which reads a `#{…}` in it as shell text, and `afk lint` warns at each (§16.4) | no |
| `exec(argv: list[str], ~timeout := 10m, ~detached := false, ~capture := true, ~cwd := ".", ~env: map[str, str] = { }) -> result[afkd.Process_Result, afkd.Process_Error]` | runs `argv[0]` with each further item as one argument, and no shell | no |
| `queue(q: afkd.Queue, ~priority: afkd.Priority = Normal, ~weight := 1) -> afkd.Scope` | a withable: runs its block on one place of lane `q`, at its `priority=` and `weight=` (§9.4) | no |
| `unqueue(q: afkd.Queue) -> afkd.Scope` | a withable: gives back the run's place on lane `q` for its block, and takes it again after (§9.4) | no |
| `len(x) -> int` | the items of a list, the entries of a map, the characters of a string (§2.2) | yes |
| `int(x: float) -> int` | drops the fraction, rounding toward zero (§2.2) | yes |
| `float(x: int) -> float` | the nearest double, which is `x` exactly up to 2⁵³ | yes |
| `fail(reason := "failed") -> !` | ends the run with a fault (§4.9); it never returns | yes |
| `inspect(x: T, ~want: str? = nil)` | in a test, fails it unless `x` written as source, on one line, is `want`; a statement only (§19.5) | no |
| `ok(r: result[T, E]) -> T?` | the `Ok` value of `r`, or `nil` on `Err` (§3.5) | yes |
| `Ok(value) -> result[T, E]` | a result that worked, holding `value`; its `E` comes from where it stands (§2.13) | no |
| `Err(error) -> result[T, E]` | a result that did not, holding `error`; its `T` comes from where it stands (§2.13) | no |

**`sh`** runs the string `cmd` with `/bin/sh` in a process group of its own, in the current directory, and gives `Ok` of an `afkd.Process_Result` when it exits 0, and `Err` of an `afkd.Process_Error` when it does not (§2.8):

- **The string** goes to `/bin/sh -c` as written, so pipes, `&&`, redirects, globs and `$VARS` work. `#{…}` in it is ordinary interpolation and is not quoted; quoting is what a `$` line does (§4.10). A program and its arguments that no shell may read are `exec`'s, below.
- **A missing program** gives an `Err` whose `code` is `127`, whose `message` is `exit status 127`, and whose `stderr` holds the shell's `not found` line.
- **`timeout`** bounds the call, 10 minutes unless written. When it runs out, the process group gets SIGTERM, then SIGKILL 10 seconds later, and the result is an `Err` whose `code` is `-1` and whose `message` is `timed out after 10m`, in the timeout's own spelling. There is no unbounded call: a long command writes its bound, `timeout=4h`.
- **`detached=true`** returns `Ok` as soon as the command is spawned, its `stdout` and `stderr` empty, and the command is never awaited, so it takes no `timeout`. A command that cannot be spawned is an `Err`.
- **What the command starts** belongs to the command. When it ends, times out or is cancelled, all of it is stopped. All it wrote is read, and more output is waited for up to 2 seconds after its own process ends, so a process it left holding the output open does not hold the call. What is to live on is started with `detached=true`. In a script (§18.3), and under a daemon that cannot make systemd scopes, only the command's process group is stopped, so a process that moved to a group or session of its own lives on.
- **`capture=false`** streams the output to the run's log only and leaves `stdout` and `stderr` empty. Otherwise all of the output is captured, with no cap, and it reaches the log too.
- **`cwd`** resolves against the current directory, and **`env`** overlays variables on those already in effect (§17.4), for this call only.
- A `$` line is `sh` with its defaults, as a statement or as a value (§4.10). It takes no options: a command that needs them is an `sh(…)` or `exec(…)` call.
- **Duplicates.** A command a std function covers is a warning: an `sh` string with none of `$`, `*`, `?`, `|`, `&&`, `;`, `<`, `>` and a backtick, or an `exec` list whose leading items are plain strings, that starts with `git fetch` (`git.fetch`), `git merge-base --is-ancestor` (`git.is_merged`), `mkdir` (`fs.make_dir`), `rmdir` or `rm` with a recursive flag (`fs.remove_dir`), or `rm` (`fs.remove_file`). `sh("rm -f $AFKD_SCRATCH_DIR/*.ok")` does not warn.

**`exec`** runs a program and its arguments, `argv`, where no shell reads any item, and gives the same result as `sh`:

- **Each item is one argument.** afkd hands the items to `/bin/sh -c '"$@"' /bin/sh <item> …` only as positional arguments, to look `argv[0]` up, on the `PATH`, as a builtin or a function, and to enter `cwd`. Each further item reaches the program as exactly one argument, byte for byte: a `$`, a `*`, a `;`, a space or `FOO=bar` in one is literal. Items are strings, so a number is written `int.to_str(n)`. The run's log and tree show the call as its items joined by spaces, each shell-quoted where it needs it.
- **Everything else is `sh`'s.** `timeout` and its ladder, `detached`, `capture`, `cwd`, `env`, a missing program's `127` and the duplicates warning read as they do for `sh`.
- A literal empty list, `exec([ ])`, is a load error, and a list that is empty when the call runs fails the run.

<!-- validate: steps -->
```afk
name := "café menu; r2 — メニュー"
match exec(["cp", "-r", "drafts/#{name}", "#{run.scratch_dir}/#{name}"], timeout=2m) {
  Ok(_) => {}
  Err(copied) => fail("cp: #{copied.message}\n#{copied.stderr}")
}
count := match sh("ls drafts | wc -l", capture=true, cwd="site") {
  Ok(listed) => listed.stdout
  Err(e) => fail("ls: #{e.message}")
}
match sh("./serve --port 5173", detached=true, env={ PORT: "5173", LANG: "ja_JP.UTF-8" }) {
  Ok(_) => {}
  Err(served) => fail("the server did not launch: #{served.message}")
}
$ echo #{count} #{int.to_str(len(name))} #{bool.to_str(list.contains([ "a", "b" ], "b"))}
```

`cp` gets `drafts/café menu; r2 — メニュー` as one argument, and `len(name)` is 20.

**`int`, `float` and `len`** give a new value from their argument and leave it as it was. The functions that read a list or a map, `list.contains`, `list.sort`, `map.keys` and the rest, are the packages' own (§14.24, §14.25).

**Errors**

- `sh takes a string`, for `sh([ "make", "test" ])` or any `list`. Hint: `write exec([ "make", "test" ])`, the call's own arguments under the other name.
- `expected str, found int`, for `sh(3)`, with the note `parameter cmd of sh takes a str`.
- `exec takes a list[str]`, for `exec("make test")`. Hint: `write sh("make test")`, the call's own arguments under the other name.
- `expected list[str], found int`, for `exec(3)`, with the note `parameter argv of exec takes a list[str]`.
- `the command list is empty`, for `exec([ ])`. Hint: `name the program as its first item, as in exec([ "make", "test" ])`.
- `detached=true cannot take a timeout`. Hint: `drop the timeout, or set detached=false`.
- `timeout is named-only` (§3.7), and the other errors of binding an argument.
- `expected a list, map or str, found int`, for `len(3)`.
- `unknown name "contains"`, for a bare call of `contains`, `sort`, `reverse`, `unique`, `slice`, `keys`, `values`, `has_key` or `delete_key`, which are functions of `std:list`, `std:map` and `std:str`, not of the prelude. Hint: `sort is in std:list: list.sort`, the package and its function under the file's name for it, `contains is in std:str and std:list: str.contains or list.contains` where two packages hold one, and nothing for `delete_key`, which is `map.delete(mut m, key)` (§14.25).
- `unknown name "lenn"`. Hint: `did you mean "len"?`, and the same for each prelude function.
- `prelude function "sh" is not a value` (§3.7).
- `inspect is only for tests`, for an `inspect(…)` anywhere but directly in the body of a test: a proc, a constant, a setting, a parameter's default or a proc written inline (§19.5). Hint: `call inspect in a test block`. A proc's call is the one error, whatever its arguments are.
- Warning: `this sh command duplicates fs.make_dir`, and the same for each std function. Hint: `call fs.make_dir(…), which needs no shell`. For an `exec` list, `this exec command duplicates fs.make_dir`, with the hint `call fs.make_dir(…) instead`.
- Fails the run: `exec's command list is empty`, `sh's timeout cannot be negative`, `exec's timeout cannot be negative`, and `int: <x> is outside the 64-bit integer range` (§2.2).

### 14.3 `fs`

| Signature | Does | At load |
| --- | --- | --- |
| `fs.read_file(path: str) -> result[str, fs.Error]` | the file's text; or the error of why it could not be read | no |
| `fs.write_file(path: str, text: str) -> result[nil, fs.Error]` | writes `text` as the file's whole content | no |
| `fs.is_file(path: str) -> bool` | whether a regular file is there | no |
| `fs.is_dir(path: str) -> bool` | whether a directory is there | no |
| `fs.exists(path: str) -> bool` | whether anything is there | no |
| `fs.make_dir(path: str, ~parents := false) -> result[nil, fs.Error]` | creates a directory; `parents=true` creates its missing parents and accepts one that exists | no |
| `fs.remove_file(path: str, ~force := false) -> result[nil, fs.Error]` | deletes a file; `force=true` accepts one that is missing | no |
| `fs.remove_dir(path: str, ~recursive := false, ~force := false) -> result[nil, fs.Error]` | deletes an empty directory; `recursive=true` deletes a tree, `force=true` accepts one that is missing | no |
| `fs.list_dir(path: str) -> result[list[str], fs.Error]` | the names in the directory, sorted; or the error of why it could not be read | no |
| `fs.glob(pattern: str) -> result[list[str], fs.Error]` | the paths `pattern`'s `*`, `?` and `**` match, sorted; or the error of why the pattern is wrong | no |
| `fs.copy(from: str, to: str) -> result[nil, fs.Error]` | copies a file, or a directory whole, to `to` | no |
| `fs.move(from: str, to: str) -> result[nil, fs.Error]` | moves a file or a directory to `to` | no |
| `fs.append_file(path: str, text: str) -> result[nil, fs.Error]` | adds `text` at the file's end, creating a missing file | no |
| `fs.stat(path: str) -> result[fs.Stat, fs.Error]` | the entry's size, modified and changed times and kind; or the error of why it could not be read | no |
| `fs.sha256(path: str) -> result[str, fs.Error]` | the SHA-256 of the file's bytes; or the error of why it could not be read | no |
| `fs.symlink(target: str, link: str) -> result[nil, fs.Error]` | makes `link` a symbolic link to `target`, replacing a link already there | no |
| `fs.temp_dir() -> afkd.Scope` | a withable: runs its block in a new directory, removed after it | no |
| `fs.lock(path: str) -> afkd.Scope` | a withable: holds an exclusive lock on the file `path` for its block | no |

- **`fs.read_file`** returns a result: `Ok` of the text, or `Err` of the error, read with `match` or `ok(…) ??` (§4.13). Its error's `message` is the bare reason: `no such file`, `permission denied`, `is a directory`, `not UTF-8 text`, or the host's own text.
- **`fs.write_file`** creates the file or replaces its whole content, as UTF-8. It writes a temporary file beside it and renames it over, so a reader never sees half a file and a failed write leaves the old content. It never creates a missing parent: call `fs.make_dir(dir, parents=true)` first. Its error's `message` is `no such directory`, `permission denied`, `is a directory`, or the host's text.
- **The predicates** answer and cannot fail, so they return a `bool`. One alone as a statement is §4.2's warning.
- **`fs.make_dir`, `fs.remove_file` and `fs.remove_dir`** return `Ok()`, or `Err` of an error whose `message` says what stopped them: `file not found: <path>`, `not a file: <path>`, `directory not found: <path>`, `not a directory: <path>`, or `could not create <path>: <reason>` and `could not delete <path>: <reason>`. Without `parents`, `fs.make_dir` fails when the directory exists already or a parent is missing. `force` accepts only a missing target: a removal that fails on one that is there is still an error.
- **`fs.list_dir`** gives every name in the directory but `.` and `..`, a hidden one too, sorted byte-wise, as `list.sort` sorts strings. A link to a directory is listed through. Its error's `message` is `no such directory`, `not a directory`, `permission denied`, `a name in it is not UTF-8`, or the host's text.
- **`fs.glob`** splits its pattern on `/` and drops empty names. `*` matches any run of characters within one name, and `?` one character. `**`, which must be a whole name, matches zero or more directories, so `docs/**/*.md` finds `docs/a.md` and `docs/日本/b.md`; as the last name it matches every entry beneath. None of the three matches a name that starts with `.` unless the pattern's name starts with one too, so `**` never walks into `.git`. `**` never enters a symlinked directory, so it cannot loop, but a `*` or a literal name follows one. There is no escape and no `[…]`: `[` is an ordinary character.
- **A glob's paths** are the pattern's literal names as written, joined by `/` to the names matched: relative for a relative pattern, so `./docs/*.md` gives `./docs/a.md`, and absolute for an absolute one. They are sorted byte-wise, with no path twice. A pattern that matches nothing gives `Ok([ ])`. A directory the walk cannot read, and a name that is not UTF-8, are skipped, as a shell skips them. The error, whose `path` is the pattern, is only `the pattern is empty` or `** must be a whole name between separators, as in "docs/**/*.md"`.
- **`fs.copy`** copies a file with its permission bits, replacing a file at `to`; a link given as `from` is followed. A directory is copied whole to a `to` that must not exist: links inside it are copied as links, and fifos, sockets and devices are skipped. `to` is always the copy itself, never a directory to copy into, as `cp` would guess. A directory copy that fails partway leaves what it copied.
- **`fs.move`** renames `from` to `to`, a link as the link. Across devices it copies, then removes `from` only once the copy landed. A file at `to` is replaced; a directory at `to` never is. A move onto another name of the same file, a hard link to it, changes nothing, as `rename` does.
- **A copy's or a move's error** names the side that failed in its `path`: `no such file` for a missing `from`; `no such directory` for a missing parent of `to`, `already exists` for a directory onto anything, `is a directory` for a file onto a directory, and `cannot copy a directory into itself` or `cannot move a directory into itself`, all on `to`. `fs.copy` onto `from` itself, through a link or a hard link too, is `from and to are the same file`, and the file is left whole. `permission denied`, or the host's text, is on whichever side refused.
- **`fs.append_file`** adds `text` as UTF-8 at the file's end, creating a missing file, as a shell's `>>` does. It never creates a missing parent. Its errors are `fs.write_file`'s.
- **`fs.stat`** reads the entry itself and does not follow a link. An `fs.Stat` has the fields `size`, an `int` of bytes, `modified`, a `time.Time` in whole seconds, `changed`, a `time.Time` in whole seconds of when the entry itself last changed, its ctime, the link's own for a link, so a file copied with its times kept or unpacked from an archive shows when it arrived, and `is_file`, `is_dir` and `is_link`, `bool`s of which at most one is true: none is for a fifo, a socket or a device. It does not compare and does not interpolate. A failed `fs.stat` is an `Err`, since there is no entry to describe, and its error is `fs.read_file`'s, `no such file` among them.
- **`fs.sha256`** gives the file's checksum, its bytes read in pieces, and its error is `fs.read_file`'s (§14.13).
- **`fs.symlink`** writes `target` as given, so a relative target is relative to the link's own directory, as with `ln -s`. A link already at `link` is replaced in one rename, as `ln -sfn` replaces it. Any other entry there is `already exists`. The error's `path` is `link`.
- **`with fs.temp_dir()`** makes `temp-<n>` under the run's scratch dir, the first `n` free from 1, and moves the current directory into it for the block (§17.3). A jail always binds the scratch dir read-write (§8.2). `with` binds no name, so the block reaches the directory as its current one: `path.abs(".")` names it, and a path taken before the `with` needs `path.abs` first. The directory and all in it are removed when the block ends, however it ends. One that cannot be removed is reported as a `✗` line under the scope's line, and the block's outcome stands.
- **`with fs.lock(path)`** opens the file `path`, creating it and never truncating it, and holds an exclusive `flock` on it for the block. Every process that locks the same file waits for it: another run, another service, another daemon. A lock held elsewhere is tried again every 25ms, and the `fs.lock("…")` step's line prints when the block opens, before the wait, so a run that waits shows what it waits on. Waiters are not served in order. A block inside another on the same file, its path resolved, goes straight through, as a held lane does, so a proc that locks can call another that locks the same file. The two must name it alike once joined to the current directory: a block that reaches the file another way, through `..` or a linked directory, waits on its own lock until an abandon. Parallel branches that each take the lock still wait for each other. The file is left in place after the block, since removing it would race a waiter that has it open.
- **The withables return an `afkd.Scope`, not an error**, so a withable that cannot be set up fails the run at the `with`, its block not run, as `git.worktree` does.
- **The writes are nodes of the run tree** (§17.7), labelled as the call is written: `fs.copy("docs", "backup")`, `fs.move(…)`, `fs.append_file(…)`, `fs.symlink(…)`. `with fs.temp_dir()` is a node labelled `fs.temp_dir()` and then the directory it made, and `with fs.lock(…)` one labelled `fs.lock("build.lock")`. A write that fails says why on its node (§17.7). `fs.list_dir`, `fs.glob`, `fs.stat` and `fs.sha256` open none.

<!-- validate: steps -->
```afk
dir := "#{run.scratch_dir}/notes — メモ"
match fs.make_dir(dir, parents=true) {
  Ok() => {}
  Err(made) => fail("cannot make #{made.path}: #{made.message}")
}
mut plan := ""
match fs.read_file("plans/今週の計画.md") {
  Ok(text) => plan = text
  Err(err) => plan = "no plan yet: #{err.message}"
}
match fs.write_file("#{dir}/plan.md", plan) {
  Ok() => {}
  Err(written) => fail(written.message)
}
if fs.exists("cache") && !fs.is_file("cache") {
  _ = fs.remove_dir("cache", recursive=true, force=true)
}
_ = fs.remove_file("#{dir}/stale.lock", force=true)
```

A deploy script that packs its pages in a scratch directory and keeps the build under a lock, so two runs never write it at once:

```afk
import "std:fs"
import "std:int"
import "std:io"
import "std:path"
import "std:time"

main :: proc() {
  site := path.abs("site — 日本")
  with fs.lock("#{site}.lock") {
    mut pages: list[str] = []
    match fs.glob("#{site}/docs/**/*.md") {
      Ok(found) => pages = found
      Err(bad) => fail("#{bad.path}: #{bad.message}")
    }
    with fs.temp_dir() {
      for page in pages {
        match fs.copy(page, path.base(page)) {
          Ok() => {}
          Err(copied) => fail("cannot copy #{copied.path}: #{copied.message}")
        }
      }
      $ tar -czf pages.tgz *.md
      _ = fs.make_dir("#{site}/releases", parents=true)
      match fs.move("pages.tgz", "#{site}/releases/pages.tgz") {
        Ok() => {}
        Err(moved) => fail("cannot keep the build: #{moved.message}")
      }
    }
    match fs.stat("#{site}/releases/pages.tgz") {
      Ok(stat) => io.println("#{int.to_str(stat.size)} bytes at #{time.to_str(stat.modified)}")
      Err(err) => fail(err.message)
    }
    _ = fs.symlink("releases/pages.tgz", "#{site}/current.tgz")
    names := fs.list_dir("#{site}/releases") |> ok ?? []
    _ = fs.append_file("#{site}/deploy.log", "#{int.to_str(len(names))} releases ✓\n")
  }
}
```

**Errors**

- `expected str, found result[str, fs.Error]`, for `fs.read_file(p)` where its text is expected, and `fs.read_file(p) gives one result[str, fs.Error], not 2 values` for `text, err := fs.read_file(p)` (§4.3). Hint: `match it: match fs.read_file(p) { Ok(text) => …; Err(err) => … }`. `fs.list_dir`, `fs.glob`, `fs.stat` and `fs.sha256` read the same.
- `std namespace fs has no member "read"`, for `fs.read`. Hint: `write fs.read_file`.
- `std namespace fs has no member "<name>"`. Hint: the member it is close to, `did you mean "glob"?` for `fs.globb`, or else `its members are read_file, write_file, is_file, is_dir, exists, make_dir, remove_file, remove_dir, list_dir, glob, copy, move, append_file, stat, sha256, symlink, temp_dir and lock`.
- `missing argument to of fs.copy`, for `fs.copy(from)`, and `missing argument link of fs.symlink`, for `fs.symlink(target)`.
- `expected str, found int`, with the note `parameter pattern of fs.glob takes a str`, for `fs.glob(3)`. Hint: `write "3"`.
- `fs.Stat has no field "<field>"`. Hint: `its fields are size, modified, changed, is_file, is_dir and is_link`.
- `cannot interpolate an fs.Stat`. Hint: `#{…} takes a str`.
- `an afkd.Scope is valid only directly after with`, for `fs.temp_dir()` or `fs.lock(…)` outside a `with`. Hint: `enter it: with fs.temp_dir() { … }`.
- `fs.read_file is a function`. Hint: `call it: fs.read_file(…)`.
- `std namespace fs is not a value`. Hint: `name one of its members, as in fs.<name>`.
- `unknown name "yes"`, for `parents=yes`, with the note `std functions take no bare enum words`. Hint: `did you mean "true"?`.
- `the result[nil, fs.Error] that fs.make_dir returns is never used` (§4.2), a load error.
- Fails the run: `fs.temp_dir: could not create <dir>: <reason>` and `fs.lock: could not open <path>: <reason>`.
- Ends the run stopped, not failed (§17.6): `stopped while waiting on lock <path>`, for an abandon that comes while the block waits; a drain waits for the lock.
- Reported, the block's outcome standing: a `✗ fs.temp_dir failed: fs.temp_dir: could not remove <dir>: <reason>` line under the scope's line, for a temp dir that cannot be removed after its block.

### 14.4 `git`

| Signature | Does | At load |
| --- | --- | --- |
| `git.fetch(remote: str, ref: str, ~repo: str? = nil) -> result[afkd.Process_Result, afkd.Process_Error]` | `git fetch <remote> <ref>` | no |
| `git.is_merged(commit: str, ~into: str, ~repo: str? = nil) -> result[bool, git.Error]` | whether `commit` is an ancestor of `into` | no |
| `git.worktree(rev: str, ~repo: str? = nil) -> afkd.Scope` | a withable: a throwaway worktree cut from `rev` | no |
| `git.rev_parse(rev: str, ~repo: str? = nil) -> result[str, git.Error]` | the full hash of the object `rev` names; or the error of why git names none | no |
| `git.current_branch(~repo: str? = nil) -> result[str?, git.Error]` | the branch `HEAD` is on, `nil` on a detached head; or the error of why git cannot tell | no |
| `git.is_clean(~repo: str? = nil) -> result[bool, git.Error]` | whether nothing is staged, unstaged or untracked; or the error of why git cannot tell | no |
| `git.changed_files(from: str, ~to := "HEAD", ~repo: str? = nil) -> result[list[str], git.Error]` | the paths that differ between `from` and `to`; or the error of why git cannot compare them | no |
| `git.checkout(rev: str, ~repo: str? = nil) -> result[nil, git.Error]` | checks out `rev`: its branch, or a detached head at it | no |
| `git.reset(rev: str, ~hard := false, ~repo: str? = nil) -> result[nil, git.Error]` | moves the current branch and the index to `rev`; `hard=true` the working tree too | no |
| `git.rebase(onto: str, ~repo: str? = nil) -> result[nil, git.Error]` | replays the current branch's commits onto `onto`; a rebase that stops is aborted | no |
| `git.add(paths: list[str], ~repo: str? = nil) -> result[nil, git.Error]` | stages `paths`, their removals included | no |
| `git.commit(message: str, ~repo: str? = nil) -> result[nil, git.Error]` | commits what is staged with `message` | no |
| `git.push(remote: str, ref: str, ~force := false, ~repo: str? = nil) -> result[nil, git.Error]` | pushes `ref` to `remote`; `force=true` overwrites what is there | no |
| `git.clone(url: str, dir: str) -> result[nil, git.Error]` | clones `url` into the new directory `dir` | no |

- **Every call but `git.worktree`** runs one git command through `/bin/sh` in the current directory, or in the checkout `repo` names, as `sh` does with its defaults: captured, bounded at 10 minutes, and one command node in the run's tree. Each argument reaches git as one word. Every call but `git.fetch` and `git.is_merged` puts a revision, ref, remote or url after `--end-of-options`, and a path after `--`, so a value that starts with `-` never reaches git as a flag. A command that needs longer, such as a large clone, is an `sh` call with options, `sh("git clone …", timeout=1h)` (§14.2).
- **`repo`** names the checkout a call acts on, and every call but `git.clone`, which makes one, takes it. `nil`, the default, is the current directory's, and a relative path is resolved against the current directory, so `git.is_clean(repo="../plugins")` reads the checkout beside it. A call given a `repo` runs `git -C <repo>`, so a `repo` that is no checkout fails the call as git fails it, with git's own message: a read or a write gives `Err` of a `git.Error`, `exit status 128: fatal: not a git repository …`, or for a directory that is not there `exit status 128: fatal: cannot change to '<repo>': No such file or directory`; `git.fetch` gives the same as an `afkd.Process_Error`; and `with git.worktree` fails the run at the `with`.
- **`git.fetch`** gives the result of `git fetch <remote> <ref>` as `sh` does: `Ok` of an `afkd.Process_Result`, or `Err` of an `afkd.Process_Error`.
- **`git.is_merged`** runs `git merge-base --is-ancestor`, and gives `Ok(true)` when `commit` is reachable from `into` and `Ok(false)` when it is not. `into` is named-only and required.
- **`git.rev_parse`** runs `git rev-parse --verify`, and gives the full hash of the object `rev` names: the commit of a branch or of `HEAD~1`, and the tag object of an annotated tag. `v1.0^{commit}` names that tag's commit.
- **`git.current_branch`** runs `git symbolic-ref HEAD`, and gives the branch without its `refs/heads/`: `feat/日本` for `refs/heads/feat/日本`. On a detached head it gives `Ok(nil)`. A new repository's branch is named before its first commit.
- **`git.is_clean`** gives `true` when `git status --porcelain` lists nothing: no change staged, no change unstaged and no untracked file. An ignored file does not count.
- **`git.changed_files`** runs `git diff --name-only` between the commits `from` and `to`: every path that differs between the two, in git's order, relative to the repository's top. A rename lists its old path and its new one, and a deleted file is listed. A name comes back as git stores it, with no quoting: `notes — メモ.md`, `it's "quoted".md`.
- **A read that fails**, as outside a repository, for an unknown revision, or with git missing, gives an `Err` of a `git.Error`. Each read returns a result (§4.13).
- **The writes**, `checkout`, `reset`, `rebase`, `add`, `commit`, `push` and `clone`, give `Ok()` when git exits 0, and `Err` of a `git.Error` when it does not.
- **A `git.Error`'s `message`** is how git ended, and what git wrote to stderr, or to stdout when stderr is empty: `exit status 128: fatal: Not a valid object name nope`, and for a commit with nothing staged `exit status 1: On branch main` and the rest of git's status, which ends `nothing to commit, working tree clean`. A command that wrote nothing gives the bare `exit status 128`, a killed one `killed by SIGTERM`, a timed-out one `timed out after 10m`.
- **`git.checkout(rev)`** checks out a branch, or detaches `HEAD` at any other revision. A branch only a remote has, such as `feat/日本` beside `origin/feat/日本`, is created to track it.
- **`git.reset(rev)`** is git's mixed reset: it moves the current branch and the index to `rev`, and leaves the working tree. `hard=true` resets the working tree too.
- **`git.rebase(onto)`** replays the current branch's commits onto `onto`. A rebase that stops, as on a conflict, is aborted before the call returns, so the branch and the working tree are as the call found them, and its `git.Error` carries git's own message. A rebase already in progress, from a `$ git rebase` that stopped or a run killed mid-rebase, is left as it is, with whatever was resolved in it: git refuses to start another, and that refusal is the call's `git.Error`. A job that resolves conflicts runs `$ git rebase` itself.
- **`git.add(paths)`** stages each path, a removed file's removal included: `git.add([ "." ])` stages everything under the current directory. An empty list stages nothing and gives `Ok()`.
- **`git.commit(message)`** commits what is staged. Nothing staged is an error.
- **`git.push(remote, ref)`** pushes `ref`, one word that may be a refspec: `"HEAD:refs/heads/main"`. `force=true` pushes with `--force`.
- **`git.clone(url, dir)`** clones into `dir`, relative to the current directory, which must be missing or empty.
- **Anything else git does** is a `$ git …` line, or an `sh("git …")` call where it needs options (§14.2).
- **`with git.worktree(rev)`** checks `rev` out into a throwaway worktree of the current directory's repository, under its `.afkd/worktrees/`, on the branch `afkd/run/<identity>/<token>` (§12.7), and moves the current directory into it for the block. A worktree a crashed run left in its place is removed and a branch of that name reset, rather than refused. At teardown the worktree is force-removed and its branch deleted, however the block ended (§4.12). Teardowns of one repository take turns, the `parallel` branches of one run among them, and a git lock another process holds is waited out a few times, about three seconds in all. A teardown git still refuses is a failure on the worktree's line, `git.worktree teardown: could not remove <dir>: <git's words>`, or `could not delete branch <branch>: …` when only the branch is kept. The run's outcome is unchanged, and the copy and branch git kept are left in place.
- **`with git.worktree(rev, repo=dir)`** cuts the worktree from the repository at `dir` instead, under that repository's `.afkd/worktrees/`, on the same branch name in that repository, and moves the current directory into it. Teardown removes the worktree and its branch from that repository, and the current directory's repository is left as it is. One of another repository may stand inside a `with git.worktree` of the run's own: each is cut and removed in its own repository.
- A `with git.worktree` inside another of the same repository, with no `parallel` branch or tool call between the two, fails the run at the inner `with`, and its block does not run. It is the same repository however the inner one names it: by default, by the repository's path, or by a directory in the outer worktree, such as `repo="."`. The outer worktree, its files and its branch are left as they are, and its teardown removes them as usual. Each `parallel` branch can cut one of its own, and so can a proc an agent calls as a tool (§7.6).

```afk
import "std:fs"
import "std:git"
import "svc:manual"

release_notes :: service(manual) {
  work_dir "/srv/afkd"

  on_run proc(_run) {
    match git.fetch("origin", "release/2.0") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }
    merged := git.is_merged("feat/日本語", into="origin/release/2.0") |> ok ?? fail("cannot tell")
    if !merged { return }
    with git.worktree("origin/release/2.0") {
      match fs.read_file("CHANGELOG.md") {
        Ok(notes) => $ ./publish-notes.sh #{notes}
        Err(read_err) => fail(read_err.message)
      }
    }
  }
}
```

A build that commits and pushes with no `$ git`:

```afk
import "std:fs"
import "std:git"
import "std:int"
import "svc:manual"

changelog :: service(manual) {
  work_dir "/srv/afkd"

  on_run proc(_run) {
    if !fs.is_dir("vendor/plugins") {
      match git.clone("https://example.com/afkd-plugins.git", "vendor/plugins") {
        Ok() => {}
        Err(cloned) => fail(cloned.message)
      }
    }
    match git.fetch("origin", "feat/日本語") {
      Ok(_) => {}
      Err(fetched) => fail("git fetch: #{fetched.message}")
    }
    match git.checkout("feat/日本語") {
      Ok() => {}
      Err(moved) => fail(moved.message)
    }
    match git.rebase("origin/main") {
      Ok() => {}
      Err(stopped) => fail("the rebase stopped, and was aborted: #{stopped.message}")
    }
    mut on := ""
    match git.current_branch() {
      Ok(branch) => on = branch ?? fail("HEAD is detached")
      Err(err) => fail(err.message)
    }
    mut files: list[str] = []
    match git.changed_files("origin/main") {
      Ok(changed) => files = changed
      Err(diff_err) => fail(diff_err.message)
    }
    summary := "#{int.to_str(len(files))} files differ from main\n"
    match fs.write_file("ノート/changes — 日本.md", summary) {
      Ok() => {}
      Err(wrote) => fail(wrote.message)
    }
    if git.is_clean() |> ok ?? false { return }
    match git.add(["ノート/changes — 日本.md"]) {
      Ok() => {}
      Err(staged) => fail(staged.message)
    }
    match git.commit("docs: what #{on} changes ✓") {
      Ok() => {}
      Err(done) => fail(done.message)
    }
    match git.push("origin", "HEAD:refs/heads/#{on}") {
      Ok() => {}
      Err(pushed) => {
        _ = git.reset("HEAD~1")
        fail("the push was refused: #{pushed.message}")
      }
    }
    sha := git.rev_parse("HEAD") |> ok ?? "HEAD"
    $ echo pushed #{sha}
  }
}
```

A worktree of a second checkout, cut inside the service's own:

```afk
import "std:git"
import "svc:manual"

bump_plugins :: service(manual) {
  work_dir "/srv/afkd"

  on_run proc(_run) {
    plugins := "/srv/afkd-plugins — 日本"
    with git.worktree("origin/master") {
      version := git.rev_parse("HEAD") |> ok ?? fail("no HEAD")
      $ cargo build --release
      with git.worktree("origin/main", repo=plugins) {
        $ ./bump-afkd.sh #{version}
        match git.add(["."]) {
          Ok() => {}
          Err(staged) => fail(staged.message)
        }
        match git.commit("chore: build against afkd #{version} ✓") {
          Ok() => {}
          Err(done) => fail(done.message)
        }
        match git.push("origin", "HEAD:refs/heads/main") {
          Ok() => {}
          Err(pushed) => fail(pushed.message)
        }
      }
    }
    on := git.current_branch(repo=plugins) |> ok
    $ echo the checkout stays on #{on ?? "a detached head"}
  }
}
```

**Errors**

- `a condition is a bool, found result[bool, git.Error]`, for `if git.is_merged(…) { … }`, and `expected str, found result[str, git.Error]` for another read where its value is expected (§2.13). Hint: `read it with match, or drop the error where it shows: ok(git.is_merged(…)) ?? …`.
- `result[bool, git.Error] values cannot be compared`, for `git.is_merged(…) == nil` (§4.13).
- `missing argument into of git.is_merged`, and `into is named-only` (§3.7).
- `missing argument rev of git.checkout`, and `hard is named-only`. Hint: `pass it by name: hard=true` (§3.7).
- `repo is named-only`, for `git.is_clean("../plugins")`. Hint: `pass it by name: repo="../plugins"` (§3.7). `git.clone` takes no `repo`: `git.clone has no parameter "repo"`.
- `std namespace git has no member "checkuot"`. Hint: `did you mean "checkout"?`, or `its members are fetch, is_merged, worktree, rev_parse, current_branch, is_clean, changed_files, checkout, reset, rebase, add, commit, push and clone`.
- `an afkd.Scope is valid only directly after with`. Hint: `enter it: with git.worktree("origin/master") { … }` (§4.12).
- `the result[afkd.Process_Result, afkd.Process_Error] that git.fetch returns is never used` (§4.2), a load error.
- `the result[nil, git.Error] that git.commit returns is never used`, a load error. Hint: `match it, as in match git.commit(…) { Ok() => { }; Err(e) => fail(e.message) }, or drop it with _ = git.commit(…)` (§4.2).
- Warning: `this sh command duplicates git.fetch` (§14.2).
- Fails the run: `could not create worktree from '<rev>': the run is inside the worktree <dir> of the same repository; a parallel branch can cut one of its own`, for a `with git.worktree` inside another of the same repository, and `could not create worktree from '<rev>': <git's message>`, for one git cannot cut, as from an unknown revision or in a `repo` that is no checkout.

### 14.5 `env`

| Signature | Does | At load |
| --- | --- | --- |
| `env.get(name: str) -> str?` | the variable `name` of the environment the code runs in, the daemon's or a jail's; `nil` when it is unset, `""` when it is empty | yes |
| `env.vars(vars: map[str, str]) -> afkd.Scope` | a withable: overlays `vars` on the child processes' environment for its block | no |

- **`env.get` reads when it is evaluated.** In a constant, a setting or a parameter default, that is at load (§17.1); in code, when the line runs. A config that needs a variable gives it a fallback with `??`, checks it against `nil`, or requires it, as a secret is: `env.get("NAME") ?? fail("NAME is unset")` fails the load when it is unset (§5.2).
- **It reads the environment of the process the code runs in.** Outside a jail that is the daemon's own. In a jailed block (§8.2) it is the jail's: the daemon's variables the jail's `env` lists, each with the daemon's value, and the ones afkd sets for the jail itself, its own `TMPDIR` and, under a network list, the proxy variables, `AFKD_JAIL_NET` and `AFKD_JAIL_NET_CONTROL`. A daemon variable the jail does not list reads `nil` there. It never sees the channel the daemon reaches the jail by, a service's `env` setting or an `env.vars` overlay: those are for child processes, which read them as `$NAME` (§17.4). A read at load still reads the daemon's environment.
- A value that is not Unicode text fails the run when code reads it. At load it reads as unset.
- **`with env.vars(vars)`** overlays `vars` for the commands and agents of its block, an inner overlay winning over an outer one. Leaving the block removes it. A variable set only inside a `jailed` block reaches a plugin the daemon starts for the block only where the jail's `env` lists it (§8.2).
- A plugin's config file reads `env.get(…)` without an import (§12.5).

```afk
import "std:env"
import "svc:interval"

HOME  :: env.get("HOME") ?? "/root"
TOKEN :: env.get("GH_TOKEN")

sync :: service(interval) {
  every 30m

  work_dir "#{HOME}/sites"

  on_run proc(_run) {
    token := TOKEN ?? fail("GH_TOKEN is unset")
    hook := env.get("HOOK_BLOG") ?? ""
    with env.vars({ GH_TOKEN: token, LANG: "ja_JP.UTF-8" }) {
      $ ./sync.sh --hook #{hook}
    }
  }
}
```

**Errors**

- `std namespace env is not a value`, for `env[…]`. Hint: `write env.get("HOOK_#{repo}")`, the key written as the call's argument.
- `std namespace env has no member "HOME"`, for `env.HOME`, with the note `env.get(name) reads a variable when it is evaluated, and is nil when it is unset`. Hint: `write env.get("HOME")`.
- `expected str, found str?`, for `env.get(…)` where a `str` goes (§2.6).
- `every slot of service "<name>" runs inside the same env.vars(…)` (§4.12).
- Fails the run: `the environment variable <name> is not valid unicode`.

### 14.6 `afkd`: services

| Signature | Completes when | At load |
| --- | --- | --- |
| `afkd.start(s: str, ~wait := false, ~timeout := 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | the service is started: its `on_start` done, whether it ended well or not | no |
| `afkd.stop(s: str, ~wait := false, ~timeout := 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | the service is stopped: drained, and its `on_stop` done | no |
| `afkd.restart(s: str, ~wait := false, ~timeout := 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | the service is started again | no |
| `afkd.run(s: str, ~wait := false, ~timeout := 10m, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | the run is delivered, not finished | no |

- **`s`** is the service's name as a string, or `self` (§10.7). The name is the service's identity, the one the CLI and `afk top` print: `develop` in package main and `lunchbox.develop` in package `lunchbox`, whatever package the call is written in. The plain name reaches the service and every live copy of it, `"develop.1"` one copy, and `"develop.#{int.to_str(i)}"` a computed one (§10.6).
- **A name written as a literal** in a daemon config's code, with no `daemon`, is checked at load against the config's own services, so a misspelt one is an error with the did-you-mean an unknown name gets (§1.4). A copy's literal names a declared service, whatever its index. A computed name is judged when the call runs: one the daemon has no service by is a no-op that returns `Ok()`, as an index past the last copy is. A script's call, and any call with a `daemon`, is the daemon's it reaches to judge, which returns `no service named … at <endpoint>` for a name it has no service by (§18.4).
- **`daemon`** is the daemon the call reaches, from `afkd.connect` (§14.7). `nil`, written or left out, is the daemon the code runs on, or a script's local daemon. With a daemon the call sends what `afk @host stop` sends, over TCP with the same waits, `timeout` and results, and a name there is never the running service: `self` names this daemon's, so `self` with a `daemon` is an error.
- **`wait`** is `false` unless written: the call sends the action and returns `Ok()` at once. With `wait=true` it returns when the action completes, as the table says, bounded by `timeout`. A call on the running service, named as `self`, by its identity or by its family's base name, never waits: `wait=true` on it is an error.
- **`timeout`** bounds a wait and nothing else, 10 minutes unless written. The action is sent first, and only the waiting is bounded: when the bound runs out, the call returns `Err` of an `afkd.Daemon_Error` whose `message` is `timed out after 10m`, in the timeout's own spelling, and the action still goes ahead. A call without `wait=true` does not wait, so it takes no `timeout`. There is no unbounded wait: a long drain writes its bound, `afkd.stop("develop", wait=true, timeout=2h)`.
- **Actions on the running service are deferred.** `afkd.stop(self)`, `afkd.restart(self)` and `afkd.run(self)`, and the same through the service's identity, return `Ok()` at once, and act when the slot's code ends, whether it ended well or not (§17.6). `afkd.start(self)` is an error: the service is running.
- **Each returns** `Ok()` when it completed or was deferred, and `Err` of an `afkd.Daemon_Error` whose `service` names `s` when a wait timed out, or when a daemon that is quitting refused to start work: `the daemon is shutting down`. A call that reaches a daemon over its endpoint also returns one when the daemon is unreachable, refuses the password or asks for one the call has none for, has no service by the name, or does not answer. Its `message` starts with the call and names the endpoint: `afkd.stop: the daemon at orion:8788 requires a password - write one in afkd.connect(…, password=…)`.
- A wait returns early when the calling service is stopped or the daemon drains (§17.6).
- **`afkd.Scope`** is a struct of `afkd` with one field, `cleanup: proc()`, which `with` runs after its block (§4.12). It is built only as `afkd.Scope { cleanup: proc() { … } }`, and only as the value a declared proc that returns `afkd.Scope` gives, last or by `return` (§5.1); the literal takes `cleanup` once, and no other field. The inline proc copies the locals it reads, as every inline proc does (§6.4), so the cleanup needs nothing passed to it. The value is never held: the proc's call stands only directly after `with`, so there is nothing to read `cleanup` off.

<!-- validate: steps -->
```afk
match afkd.stop("develop", wait=true, timeout=2h) {
  Ok() => {}
  Err(stopped) => fail("#{stopped.service} did not drain: #{stopped.message}")
}
$ ./migrate-database.sh --region 東京
_ = afkd.start("develop", wait=false)
for i in 0..<2 {
  match afkd.run("develop.#{int.to_str(i)}", wait=true) {
    Ok() => {}
    Err(ran) => fail("develop.#{int.to_str(i)}: #{ran.message}")
  }
}
orion := afkd.connect("orion", password=env.get("ORION_PASSWORD"))
match afkd.stop("lunchbox.develop", wait=true, daemon=orion, timeout=2h) {
  Ok() => {}
  Err(drained) => fail("stop on orion: #{drained.message}")
}
```

**Errors**

- `a service cannot start itself: it is already running`. Hint: `restart it with afkd.restart(self)`.
- `a service cannot wait on itself`. Hint: `drop wait=true: the call happens after this slot returns`.
- `timeout bounds a wait, and this call does not wait`. Hint: `drop the timeout, or pass wait=true`, or, on the running service, `a call on the running service never waits: drop the timeout`.
- `afkd.stop takes the service's name as a string`, at a declared service written by its name. Hint: the call with the name in quotes, `write afkd.stop("develop")`, and for a copy its string, `write "develop.1"` or `write "develop.#{int.to_str(i)}"`.
- `expected str, found afkd.Service`, with the note `parameter s of afkd.stop takes a str`, for any other service value. Hint: `write s.name`.
- `no service is named "devlop"`, at a literal in a daemon config's code that names none of its services. Hint: the nearest, with where it is declared, `did you mean "develop" (daemon.afk:3)?`, else `name a service of this config, as in "develop"`.
- `self is a service of this daemon, so it takes no daemon`, at the `daemon`. Hint: `name the service as a string, as in "develop"`, the running service's name.
- `self is valid only in a service's own slots` (§10.7).
- `the result[nil, afkd.Daemon_Error] that afkd.stop returns is never used` (§4.2), a load error.
- Fails the run: ``afkd.<verb> cannot wait on the running service``, for `wait=true` on it through a value the checker could not see, and ``afkd.<verb>'s timeout cannot be negative``.
- `an afkd.Scope is valid only directly after with`, for an `afkd.Scope { … }` literal that is not the value of a proc that returns `afkd.Scope`, hinted `give it as the value of a proc that returns afkd.Scope, and call that proc after with`; and for such a proc named as a value, hinted `call mongo there: with mongo(…) { … }` (§4.12).
- `afkd.Scope is missing field "cleanup"`, hinted `add cleanup: … to the literal`; `afkd.Scope has no field "<name>"`, hinted `its fields are cleanup`; and `expected proc(), found proc(x: int)`, with the note `field cleanup of afkd.Scope takes a proc()`, for a `cleanup` of another type.

### 14.7 `afkd`: reload, quit and capacity

| Signature | Does | At load |
| --- | --- | --- |
| `afkd.reload(~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | re-reads the config and applies it between runs | no |
| `afkd.quit(~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | quits afkd, which exits 0 for its process manager to start it again | no |
| `afkd.is_stopping() -> bool` | whether a stop, a restart or a quit is draining the run | no |
| `afkd.get_capacity(q: str, ~daemon: afkd.Daemon? = nil) -> result[int, afkd.Daemon_Error]` | reads lane `q`'s capacity as it is now (§9.3) | no |
| `afkd.set_capacity(q: str, capacity: int, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | sets lane `q`'s capacity, 0 to 32, in memory (§9.3) | no |
| `afkd.reset_capacity(q: str, ~daemon: afkd.Daemon? = nil) -> result[nil, afkd.Daemon_Error]` | restores lane `q`'s declared capacity | no |
| `afkd.connect(endpoint: str, ~password: str? = nil) -> afkd.Daemon` | names the daemon at `endpoint`, `host[:port]`, which each call made with it dials | no |

- **`afkd.reload`** asks for a reload and returns. The run that asked finishes on the config it started with, and the reload applies between runs, as `afk reload` does (§16.1). While the daemon quits, nothing is queued and the call gives an `Err`.
- **`afkd.quit`** asks afkd to drain and exit, and returns at once. The run that asked goes on to its end, as every run in flight does (§17.6).
- **`afkd.is_stopping`** is `true` once a stop, a restart or a quit drains the run it is called in, and `false` until then (§17.6). It reads the drain that wakes `time.sleep` (§14.8), so it is `true` wherever a stop cuts a sleep short: in the run's code and the procs it calls, a `parallel` branch, an agent's tool, `on_start` when a stop lands during it, and `on_stop` after a stop. A tracker's hooks run to their end whatever the stop, so a hook reads `false`. It reads the run, not a daemon, and takes no `daemon`. In a script, which no stop drains, it is `false` until Ctrl-C ends the run at its next statement (§18.3). A loop checks it before each try (§17.6).
- **`q`** is the lane's name as a string, its identity as for a service, matched as `afk queue` matches one, case aside. A literal in a daemon config's code with no `daemon` is checked at load against the config's own queues, as a service's is (§14.6).
- **`daemon`** is the daemon the call reaches, as for a service (§14.6): `nil` is the local one, and with a daemon the call is the one `afk @host reload`, `afk @host queue` or a quit sends, with the same results.
- **`afkd.get_capacity`** returns `Ok` of the capacity lane `q` has now, the declared one or the one `afkd.set_capacity`, the CLI or the dashboard last set until a reload or a restart restores it (§9.3). It returns a result, read with `match` or `ok(…) ??` (§4.13). A lane it cannot read gives an `Err` of an `afkd.Daemon_Error` whose `service` is `""`.
- **`afkd.set_capacity`** with a capacity known at load outside 0 to 32 is a load error. One computed at run time is the call's error, `capacity must be 0 to 32, not 40`. A capacity set this way lasts until a restart or a reload.
- In a script, every call that takes a `daemon` and is given none asks the local daemon (§18.4).
- **`afkd.connect`** names a daemon as the CLI's `@host[:port]` target does: a host name or an IP address, the port 8788 unless written, and an IPv6 address in brackets when it carries a port, as in `[2001:db8::1]:9000`. It dials nothing and never fails: each call made with it dials, so a host that is down, a refused password or an endpoint that is not a `host[:port]` is that call's error. An endpoint written as a literal that is not one is a load error.
- **`password`** is the one the daemon's `daemon { password }` gates its endpoint with. It is the only password the call dials with: `nil`, written or left out, dials with none, in a script and in a service's code alike. A gated daemon's call with no password gives an `Err` that says to write one, and never prompts.

The example narrows a lane for one step and then puts back the capacity it found, which may be one the dashboard set, where `afkd.reset_capacity` would restore the declared one.

<!-- validate: steps -->
```afk
mut capacity := 0
match afkd.get_capacity("heavy") {
  Ok(now) => capacity = now
  Err(err) => fail("cannot read the lane: #{err.message}")
}
match afkd.set_capacity("heavy", 1) {
  Ok() => {}
  Err(narrowed) => fail("cannot narrow the lane: #{narrowed.message}")
}
$ ./reindex.sh --lang ja
_ = afkd.set_capacity("heavy", capacity)
match afkd.reload() {
  Ok() => {}
  Err(reloaded) => $ echo "no reload: #{reloaded.message}"
}
lab := afkd.connect("lab.internal:9000", password=env.get("LAB_PASSWORD"))
on_lab := afkd.get_capacity("heavy", daemon=lab) |> ok ?? -1
$ echo "heavy on lab: #{int.to_str(on_lab)}"
```

**Errors**

- `capacity must be 0 to 32, not 33`, at the argument.
- `expected int, found result[int, afkd.Daemon_Error]`, for `afkd.get_capacity(q)` where the capacity is expected, and `afkd.get_capacity(q) gives one result[int, afkd.Daemon_Error], not 2 values` for a destructuring (§4.3).
- `afkd.set_capacity takes the queue's name as a string`, at a declared queue written by its name. Hint: `write afkd.set_capacity("heavy", 1)`, the call with the name in quotes.
- `expected str, found afkd.Queue`, with the note `parameter q of afkd.set_capacity takes a str`, for any other queue value, and the same for `afkd.get_capacity` and `afkd.reset_capacity`. Hint: `pass the queue's name as a string, as in "heavy"`.
- `no queue is named "hevy"`, at a literal in a daemon config's code that names none of its queues. Hint: `did you mean "heavy" (daemon.afk:2)?`, else `name a queue of this config, as in "heavy"`; in a config with no queue, the note `this config declares no queue` and the hint `declare it, as in hevy :: queue { capacity 1 }`.
- `std namespace afkd has no member "set_slots"`, and the same for `reset_slots`. Hint: `write afkd.set_capacity`, or `write afkd.reset_capacity`.
- `"orion:http" is not a host[:port]`, at a literal endpoint, with a note that says why, `the port must be 1 to 65535`. Hint: `write a host name or an IP address, and a port after a colon, as in "orion:8788"`.
- `cannot interpolate an afkd.Daemon`, at `#{d}` (§2.6).
- `std namespace afkd has no member "<name>"`, with the nearest or every member as its hint: `afkd.get_capcity` gets `did you mean "get_capacity"?`.
- `afkd.Run is a type, not a value`, for one of its types read as a value. Hint: `write it where a type goes, as in p: afkd.Run`.
- `std namespace afkd is not a value`. Hint: `name one of its members, as in afkd.<name>`.
- `afkd.is_stopping() cannot run at load`, at the call, in a constant, a setting or a parameter's default. Hint: `a call at load runs the std functions that compute from their arguments, and env.get, os.platform and os.hostname; call afkd.is_stopping in a slot`.

### 14.8 `time`

| Signature | Does | At load |
| --- | --- | --- |
| `time.sleep(d: duration)` | waits `d`; a statement only | no |
| `time.now() -> time.Time` | reads the clock | no |
| `time.since(t: time.Time) -> duration` | how long ago `t` was read | no |
| `time.to_unix(t: time.Time) -> int` | the whole seconds from 1970-01-01T00:00:00 UTC to `t` | yes |
| `time.from_unix(seconds: int) -> time.Time` | the time `seconds` whole seconds from 1970-01-01T00:00:00 UTC | yes |
| `time.today() -> time.Time` | the first second of today's date in the run's zone, its midnight | no |
| `time.add(t: time.Time, d: duration) -> time.Time` | `t` moved by `d`, back when `d` is negative | yes |
| `time.weekday(t: time.Time) -> time.Weekday` | `t`'s day of the week in the run's zone, `Mon` to `Sun` | yes |
| `time.format(t: time.Time, layout: str) -> str` | `t` written by the strftime `layout` in the run's zone | yes |
| `time.parse(text: str, layout: str) -> result[time.Time, time.Error]` | the time `text` names when read by the strftime `layout`; or the error of why it names none | yes |
| `time.to_str(t: time.Time) -> str` | `t` as text: RFC 3339 in the run's zone, with whole seconds | yes |

- A stop of the service, or a drain of the daemon, wakes `time.sleep` at once, and that is not a fault: the code goes on with its next statement (§17.6).
- `sleep` is not a prelude function, and no other `time` function is either. A bare `sleep(…)` is an error whose hint writes the call as `time.sleep(…)`, with its import when the file lacks one.
- A `time.Time` is a moment. It has no literal and no fields, and `+` and `-` do not apply to it: `time.add` moves it. It is held like any value: in a local, a parameter, a struct field, a list or a map, and as a `time.Time?` (§2.8).
- **Two readings.** A time holds a wall-clock reading in whole seconds. One `time.now` read also holds a monotonic reading, and so does one `time.add` moved from such a time; `time.from_unix`, `time.today` and `time.parse` make a time without one. Two times that both hold a monotonic reading compare by it, under `==`, `!=`, `<`, `<=`, `>` and `>=`, so a change to the system clock during a run moves neither, and two readings of the clock are `==` only when they are the same reading. Any other two times compare by their wall seconds, so `time.from_unix(5) == time.from_unix(5)`. `time.to_unix`, `time.format`, `time.weekday` and `time.to_str` use the wall reading.
- `time.since` is rounded half up to the millisecond, as every measured duration is, and is never negative. It is a plain duration: `time.since(start) > 30m` and `30m - time.since(start)` need nothing more. For a time without a monotonic reading it is the whole seconds from it to the wall clock's now.
- **`time.to_str(t)`** writes `t` as RFC 3339 in the run's zone with whole seconds, `2026-10-09T15:16:00+02:00`, and `+00:00` in UTC: its offset is always numeric. It cannot fail. `#{…}` takes only a `str` (§1.8), so a time is written into a string as `#{time.to_str(t)}`.
- **The zone** of `time.format`, `time.today`, `time.weekday` and `time.to_str` is the local zone of the process the code runs in, which `TZ` sets: the daemon's, and in a jailed block (§8.2) `TZ` when the jail's `env` lists it, else the `/etc/localtime` the jail binds, else UTC. It is `time.parse`'s too when the text gives no offset or zone of its own.
- **`time.add`** moves the wall reading by `d`'s whole seconds, rounded down, so `time.add(t, 1500ms)` moves `time.to_unix(t)` on by 1 and `time.add(t, -500ms)` back by 1. It moves a monotonic reading by `d` exactly. A day is `24h` of elapsed time, so on the day summer time starts or ends, `time.add(time.today(), 24h)` is 01:00 or 23:00.
- **`time.today`** is the first second of today's date: its midnight, or, where a change of offset skips midnight, the first second after it.
- **`time.weekday`** gives a `time.Weekday` (§2.8), Monday first as ISO 8601 counts, the enum a `daily` or `hourly` service's `day` takes, so `time.weekday(time.now()) == PAYDAY` compares with a setting's day (§11.3). It is not ordered, so the weekend is `day == Sat || day == Sun`; `str.from_enum(day)` writes `Sat`, and `time.format(t, "%u")` gives the number, Monday 1.
- **A layout** is strftime's, as `date +FORMAT` writes it, and every other character in it is written as it is. `%-d` and the like drop a number's padding. `%c`, `%x`, `%X` and `%r` are the POSIX locale's, `Fri Oct  9 15:16:05 2026`, and the names are English. The full set is that of the Rust crate `jiff`'s strftime. A `%` that names no conversion is written as it is: `time.format(t, "%Y %Ö")` is `2026 %Ö`. So `time.format` cannot fail. The common conversions, for Friday 2026-10-09 15:16:05 in a zone at `+02:00`:

  | Conversion | Writes | Conversion | Writes |
  | --- | --- | --- | --- |
  | `%Y` | `2026` | `%H` | `15` |
  | `%y` | `26` | `%I` | `03` |
  | `%m` | `10` | `%p` | `PM` |
  | `%d` | `09` | `%M` | `16` |
  | `%e` | ` 9` | `%S` | `05` |
  | `%j` | `282`, the day of the year | `%T` | `15:16:05` |
  | `%F` | `2026-10-09` | `%s` | `1791551765` |
  | `%a` | `Fri` | `%z` | `+0200` |
  | `%A` | `Friday` | `%:z` | `+02:00` |
  | `%b` | `Oct` | `%Z` | `CEST`, the zone's abbreviation |
  | `%B` | `October` | `%Q` | `Europe/Oslo`, the zone's name |
  | `%u` | `5`, Monday 1 to Sunday 7 | `%%` | `%` |

- **`time.parse`** reads `text`, the whitespace around it trimmed, as strptime does, and the whole of it must match `layout`. The layout must give a date. A time of day left out is midnight, and fractions of a second are dropped. The text's place in time is the `%s` or the offset (`%z`, `%:z`) it gives, else the zone `%Q` reads, else the run's zone (above), where a local time a change of offset skips moves on by the gap and one it repeats is the earlier of the two.
- **A parse's error** has one field, its `message`: `cannot read "<text>" as "<layout>": <why>`, the text as it was given and the layout each quoted as a string literal writes them, and `<why>` the parser's own reason, such as `strptime parsing failed: %F failed: %m failed: failed to parse month number: parameter 'month' is not in the required range of 1..=12`. It is the `Err` of `time.parse`'s result, read with `match`, and `ok(…) ??` gives the time or a fallback (§4.13).
- **The range** of a time is -377705023201 to 253402207200 seconds, about the years -9999 to 9999. `time.from_unix` outside it fails the run, and so does `time.add` moving a time out of it.
- None of the calls opens a node in the run's tree (§17.7).
- **At load.** `time.to_unix`, `time.from_unix`, `time.add`, `time.weekday`, `time.format`, `time.parse` and `time.to_str` run at load (§5.2), in the daemon's zone, which `TZ` sets, and compute what a run computes. A time made at load holds no monotonic reading, and `time.to_str(t)` at load writes its RFC 3339 text. `time.now`, `time.since`, `time.today` and `time.sleep` read the clock and do not run at load.

<!-- validate: steps -->
```afk
start := time.now()
$ echo started #{time.to_str(start)}, unix #{int.to_str(time.to_unix(start))}
for round in 0..<12 {
  if start |> time.since > 10m {
    break
  }
  match ask writer("Draft section #{int.to_str(round + 1)} of the café guide — カフェ ✓") {
    Ok(_) => {}
    Err(e) => fail("writer: #{e.message}")
  }
}
$ echo took #{duration.to_str(time.since(start))}, #{duration.to_str(10m - time.since(start))} to spare
```

<!-- validate: steps -->
```afk
stamp := time.from_unix(1_791_551_765) |> time.to_str
label := "built at #{stamp} — ビルド ✓"
$ echo #{label}
```

With `TZ=Europe/Oslo` the `$` line prints `built at 2026-10-09T15:16:05+02:00 — ビルド ✓`, and with `TZ=UTC` `built at 2026-10-09T13:16:05+00:00 — ビルド ✓`.

<!-- validate: decl -->
```afk
wait_for :: proc(path: str, tries := 10, ~pause := 30s) -> bool {
  for _ in 0..<tries {
    if fs.is_file(path) { return true }
    time.sleep(pause)
  }
  false
}
```

A release script stamps its build with the date and reads its last commit's:

```afk
import "std:env"
import "std:int"
import "std:time"

main :: proc() {
  now := time.now()
  day := now |> time.weekday
  if day == Sat || day == Sun {
    $ echo no releases at the weekend — 週末 ✓
    return
  }
  stamp := now |> time.format("%y%m%d_%H%M")
  $ mkdir -p builds/#{stamp}
  last := $ git log -1 --format=%cd --date=format:%Y-%m-%dT%H:%M:%S%z
  date := match last {
    Ok(out) => out.stdout
    Err(e) => fail("git log: #{e.message}")
  }
  match date |> time.parse("%Y-%m-%dT%H:%M:%S%z") {
    Ok(committed) => {
      if committed |> time.since > 168h {
        $ echo the last commit is from #{time.format(committed, "%A %-d %B")}
      }
    }
    Err(err) => fail(err.message)
  }
  epoch := (env.get("SOURCE_DATE_EPOCH") ?? "0") |> int.from_str |> ok ?? 0
  $ echo sources dated #{time.format(time.from_unix(epoch), "%F")}
  next := time.today() |> time.add(24h)
  $ echo next build on #{time.format(next, "%A %F")}
}
```

**Errors**

- `unknown name "sleep"`, for a bare `sleep` that names nothing. Hint: `write time.sleep(30s), and add import "std:time" at the top of the file`, or `write time.sleep(30s)` where the file imports it.
- `time.sleep returns nothing, so it is a statement only` (§3.7).
- `time.now takes 0 positional arguments`, and `time.today` the same. Hint: `remove the extra argument`.
- `missing argument layout of time.format`, for `time.format(t)`, and the same for each argument left out, such as `missing argument seconds of time.from_unix`.
- `expected time.Time, found int`, for `time.since(5)`. Note: `parameter t of time.since takes a time.Time`.
- `expected int, found str`, for `time.from_unix("1793379900")`. Note: `parameter seconds of time.from_unix takes an int`. Hint: `write 1793379900 without quotes`.
- `expected duration, found int`, for `time.add(t, 5)`. Note: `parameter d of time.add takes a duration`.
- `expected time.Time, found result[time.Time, time.Error]`, for `time.parse(…)` where a time is expected, and `time.parse(…) gives one result[time.Time, time.Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match time.parse(…) { Ok(t) => …; Err(err) => … }`, with the call as written.
- `result[time.Time, time.Error] values cannot be compared`, for `time.parse(…) == nil` (§2.13).
- `cannot compare time.Weekday with int`, for `time.weekday(t) >= 6`. Hint: `compare values of one type`.
- `cannot order time.Weekday`, for `time.weekday(t) < time.weekday(u)`. Hint: `enum values are not ordered: compare them with == or !=`.
- `expected int, found time.Weekday`, for `s: int = time.weekday(t)`, with a note at the local.
- `time.Weekday is a type, not a value`, for `v := time.Weekday`. Hint: `write it where a type goes, as in p: time.Weekday`.
- `time.Time has no field "year"`. Hint: `a field is read off a struct, a handle, a map or an afkd value`.
- `time.Error has no field "path"`. Hint: `its fields are message`.
- `cannot apply + to time.Time and duration`. Hint: `+ takes two ints, two floats or two durations`.
- `std namespace time has no member "<name>"`. Hint: the member it is close to, `did you mean "from_unix"?` for `time.fromunix`, or else `its members are sleep, now, since, to_unix, from_unix, today, add, weekday, format, parse and to_str`, as for `time.unix` and `time.strftime`.
- `time.format is a function`, for `time.format` read without a call. Hint: `call it: time.format(…)`.
- `unknown name "today"`, for a bare `today()`. Hint: `today is in std:time: time.today`.
- `time is not imported in this file` (§12.5).
- Fails the run: `time.sleep's duration cannot be negative`; `time.from_unix's seconds must be -377705023201 to 253402207200, not <n>`; and `time.add's result must be -377705023201 to 253402207200 seconds, not <n>`.

### 14.9 `int`, `float` and `bool`

| Signature | Does | At load |
| --- | --- | --- |
| `int.from_str(s: str) -> result[int, int.Error]` | `s` as an `int`; or the error of why it is not one | yes |
| `int.to_str(n: int) -> str` | `n` as text: its decimal digits, with a `-` before a negative one | yes |
| `float.from_str(s: str) -> result[float, float.Error]` | `s` as a `float`; or the error of why it is not one | yes |
| `float.to_str(x: float) -> str` | `x` as text: the shortest decimal that reads back as the same value, never with an exponent and always with a `.`: `2.0`, `0.92`, `1250.5` | yes |

- **A number type's own package.** `import "std:int"` binds `int`, and `import "std:float"` binds `float`, beside the type and the prelude's conversion of that name (§14.2). Where a type is written, `int` is the type; a bare `int(x)` is the prelude's conversion, imported or not; `int.<name>` in an expression is the package, as are `int.Error` and `float.Error`. Imported `as whole`, the package is read as `whole.from_str`. Without the import, `int(x)` still converts, and `int.from_str(s)` is §12.5's missing-import error.
- **Trimmed, then whole.** Leading and trailing whitespace is trimmed first, so a `$` command's output parses with its trailing newline. After that, the whole string is the number: `"42abc"`, `"4 2"` and `""` are not numbers.
- **Decimal ASCII digits**, with an optional `+` or `-` glued to them, and `_` between two digits as in a literal (§1.7): `1_000` parses, and `_1`, `1_` and `1__0` do not.
- **`int.from_str`** reads digits only, and takes `-9223372036854775808`, which no literal spells.
- **`float.from_str` reads only real numbers**: digits with an optional `.` and fraction, and an optional exponent, `e` or `E` with its own sign: `1.5`, `.5`, `1.`, `42`, `1e3`, `-2.5e-3`. A digit stands on at least one side of the `.`. `nan`, `inf`, `infinity` and hex, in any case and with any sign, are not numbers, and a value too small to hold is `Ok(0.0)`.
- **The error's `message`** is the bare reason: `not a number`, or `out of range` for an int outside the 64-bit range or a float too large for a double, such as `1e309`.
- **Every `from_str` returns a result**, read with `match` or `ok(…) ??` (§4.13): `ok(int.from_str(s)) ?? fail("not a number")` is an `int`. A `from_str` never returns a `T?` or a value beside an error, here or in any std package that has one.
- **`to_str` cannot fail**, so it returns no error. `int.to_str(n)` is the decimal text of `n`, as `int.from_str` reads it back, and `float.to_str(x)` is the shortest decimal that reads back as the same value: `float.to_str(0.5)` is `"0.5"` and `float.to_str(2.0)` is `"2.0"`. They are the calls `#{…}` asks for, since it takes only a `str` (§1.8).
- **`to_str` is also a value**, of type `proc(n: int) -> str` or `proc(x: float) -> str` (§6.4), passed where such a proc is wanted, `apply(counts, int.to_str)`, or held in a local or a struct field. A call through it is a call of `to_str`, and opens no node in the run tree. It is not known at load, so a constant or a default cannot hold it. Every other std function, `int.from_str` among them, is only called.

| Text | `int.from_str` | `float.from_str` |
| --- | --- | --- |
| `" 42\n"` | `42` | `42.0` |
| `"1_000"` | `1000` | `1000.0` |
| `"-2.5e-3"` | `not a number` | `-0.0025` |
| `".5"` | `not a number` | `0.5` |
| `"9223372036854775808"` | `out of range` | `9223372036854776000.0` |
| `"1e309"` | `not a number` | `out of range` |
| `"４２"`, full-width digits | `not a number` | `not a number` |
| `"nan"`, `"-inf"`, `"Infinity"`, `"0x1p3"` | `not a number` | `not a number` |

<!-- validate: steps -->
```afk
counted := $ ./count-open-issues.sh --label 日本語
count := match counted {
  Ok(p) => p.stdout
  Err(e) => fail("count-open-issues: #{e.message}")
}
ratio := (env.get("PARK_AT") ?? "0.92") |> float.from_str |> ok ?? 0.92
match count |> int.from_str {
  Ok(n) => $ echo #{int.to_str(n)} #{float.to_str(ratio)}
  Err(err) => fail("not a count: #{count} (#{err.message})")
}
```

`bool` has a package of the same shape, and a lenient read of a flag beside it.

| Signature | Does | At load |
| --- | --- | --- |
| `bool.from_str(s: str) -> result[bool, bool.Error]` | `s` as a `bool`; or the error of why it is not one | yes |
| `bool.to_str(b: bool) -> str` | `b` as text: `true` or `false` | yes |
| `bool.parse_str(s: str) -> bool?` | `s` read as a flag, such as `yes` or `OFF`; `nil` when it is not one | yes |

- **A `bool`'s own package.** `import "std:bool"` binds `bool` beside the type, as `import "std:str"` binds `str`. Where a type is written, `bool` is the type, imported or not; `bool.<name>` in an expression is the package, as is `bool.Error`. Imported `as flag`, the package is read as `flag.from_str`, and `bool` is still the type. Without the import, `bool.from_str(s)` is §12.5's missing-import error.
- **`bool.from_str` reads the literals.** After trimming, as `int.from_str` trims, the whole string is `true` or `false`, spelled as the literals are (§1.7). Any other text is an `Err` whose `message` is `not a bool`: `"True"`, `"TRUE"`, `"1"`, `"0"`, `"yes"` and `""` among them.
- **`bool.parse_str` reads a flag as people write one.** After trimming, the whole string is one of `true`, `t`, `yes`, `y`, `on` and `1`, which are `true`, or `false`, `f`, `no`, `n`, `off` and `0`, which are `false`, in any ASCII case: `"True"`, `"tRue"`, `" ON\n"` and `"No"` all read. Any other text is `nil`: `""`, `"2"`, `"01"`, `"enabled"`, `"yes please"`, and full-width `"ｔｒｕｅ"`.
- **`bool.parse_str` returns a `bool?`, not a result**, since a text that holds no flag has no reason worth giving. Its `nil` says no flag is there (§5.7). Read it with `??`, as in `bool.parse_str(s) ?? false`, or compare it with `nil`. `match` takes no `bool?`.
- **`bool.to_str(b)` is `true` or `false`**, as `bool.from_str` reads it back, and it is a value of type `proc(b: bool) -> str`, as `int.to_str` is one. `bool.from_str` and `bool.parse_str` are only called.
- **No local, parameter or declaration is named `bool`** in a file that imports `std:bool` (§4.3, §12.6), as with `str` (§14.19): it is `` `bool` is already the package std:bool ``, while `bool` where a type is written stays the type. To keep the name for a local, import the package `as` another name, `import "std:bool" as flag`.
- **`duration` has a package of this shape too**, `std:duration`, which binds `duration` beside the type and writes a duration as text: `duration.to_str` (§14.27). It is §14.27's, not this section's.

| Text | `bool.from_str` | `bool.parse_str` |
| --- | --- | --- |
| `"true"` | `true` | `true` |
| `" false\n"` | `false` | `false` |
| `"True"`, `"TRUE"` | `not a bool` | `true` |
| `"yes"`, `"Y"`, `"on"`, `"1"` | `not a bool` | `true` |
| `"No"`, `"OFF"`, `"f"`, `"0"` | `not a bool` | `false` |
| `""`, `"2"`, `"01"`, `"enabled"`, `"yes please"` | `not a bool` | `nil` |
| `"ｔｒｕｅ"`, full-width letters | `not a bool` | `nil` |

<!-- validate: steps -->
```afk
verbose := (env.get("VERBOSE") ?? "") |> bool.parse_str ?? false
match (env.get("DRY_RUN") ?? "false") |> bool.from_str {
  Ok(dry) => {
    $ ./deploy.sh --dry-run=#{bool.to_str(dry)} --verbose=#{bool.to_str(verbose)} --region 日本
  }
  Err(err) => fail("DRY_RUN: #{err.message}")
}
```

**Errors**

- `expected int, found result[int, int.Error]`, for `int.from_str(s)` where an int is expected, and `int.from_str(s) gives one result[int, int.Error], not 2 values` for `n, err := int.from_str(s)` (§4.3). Hint: `match it: match int.from_str(s) { Ok(n) => …; Err(err) => … }`.
- `result[int, int.Error] values cannot be compared`, for `int.from_str(s) == nil` (§2.13).
- `int is not imported in this file`, and `float is not imported in this file` (§12.5). Hint: `add import "std:int" at the top of the file`, or `add import "std:float" at the top of the file`.
- `std namespace int has no member "parse"`. Hint: `its members are from_str and to_str`.
- `int.from_str is a function`, for `int.from_str` read without a call. Hint: `call it: int.from_str(…)`.
- `a constant must be known at load: int.to_str is not`, for `F :: int.to_str` (§5.2).
- `unknown std package "std:strconv"`, at the whole import, and `unknown collection "core"` for `"core:strconv"`. Hint: the imports of the parses the calls the file reads off it mean, as in `write import "std:int"; import "std:float"`, or `write import "std:int" or import "std:float"` when it reads none. The import still binds its name, so nothing else read off it is reported.
- `unknown name "strconv"`, for `strconv.parse_int` and `strconv.parse_float`, read off that import's name, or off `strconv` where nothing binds it. Hint: `write int.from_str(…)`, or `write float.from_str(…)`.
- `expected bool, found result[bool, bool.Error]`, for `bool.from_str(s)` where a bool is expected, and `bool.from_str(s) gives one result[bool, bool.Error], not 2 values` for `b, err := bool.from_str(s)` (§4.3). Hint: `match it: match bool.from_str(s) { Ok(b) => …; Err(err) => … }`.
- `cannot match a bool?`, for `match bool.parse_str(s) { … }`. Hint: `match takes a result[T, E] or an enum value`.
- `bool is not imported in this file` (§12.5). Hint: `add import "std:bool" at the top of the file`.
- `std namespace bool has no member "flag"`. Hint: `its members are from_str, to_str and parse_str`.
- `bool.parse_str is a function`, for `bool.parse_str` read without a call. Hint: `call it: bool.parse_str(…)`.

### 14.10 `json`

| Signature | Does | At load |
| --- | --- | --- |
| `json.decode[T](text: str) -> result[T, json.Error]` | the whole of `text` as a value of type `T`; or the error of where it falls short of `T` | yes |
| `json.encode(value, ~indent := false) -> str` | the JSON text of `value`, with no whitespace, or with `indent` two spaces per level and one member or item per line | yes |

- **Parsed on every call.** `text` is one JSON value (RFC 8259) with only whitespace around it. Each call parses it again, and nothing is kept between calls. Where an object repeats a key, the last one wins.
- **Limits.** Text over 16 MiB (16 777 216 bytes), or nested deeper than 128 arrays and objects, is an error, never a crash.

**Decoding.** `json.decode[T](text)` reads the whole of `text` as a value of `T`, a type the config declares for it, so a loop over an array of objects reads each row whole as its struct.

- **`T` is a type**, written as §2.1 writes one, in brackets before the call's one argument, the text (§3.7): `Row`, `list[Row]`, `map[str, int]`, `list[Row?]`, `shared.Repo`. A word there is a type whatever local of that name is in scope, and brackets that spell no type are an error.
- **Without brackets, `T` is the local's type.** A call that is the operand of an `ok(…)` on the left of a `??` in a typed local's value reads that local's type (§4.3), so `rows: list[Row] = ok(json.decode(raw)) ?? [ ]` decodes a `list[Row]` and `row: Row? = ok(json.decode(raw))` a `Row?`; in a chain `a ?? b ?? c` every operand but the last does, however it is parenthesized. A call with neither is an error: one assigned to a local already declared, returned, passed, or bound by `:=` or with no `ok(…) ??`.
- **`T` is JSON data**, the set a typed reply takes (§7.4): `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them, nested to any depth, a struct holding a list of itself included. Anything else is a load error.
- **The value is a `T`**, the `Ok` of a `result[T, json.Error]`, and where it falls short of `T` the call is an `Err`. For a `T` that is optional, as `Row?`, `null` gives `Ok(nil)`.
- **All or nothing.** The first place the text falls short of `T` is the error, and no part of the value is kept. An object read as a struct takes each of its fields and skips any other key, at any depth, so a struct that names only what a config needs reads a large answer; a typed reply and a tool call's arguments still refuse such a key (§7.4, §7.6). A field of a `T?` type that is missing or `null` is `nil`. An `int` is a number written as an integer that fits in 64 bits, with no fraction or exponent: `0.25`, `1.0` and `1e2` are errors. A `float` takes any number. An enum is a string that names one of its members. A member that carries values is read as a typed reply's is (§7.4): an object of its one key, holding its one value, or an object keyed `"0"`, `"1"` and on for several.
- **A root `null`** gives `Ok(nil)` when `T` is optional, and an `Err` otherwise.
- **A map keyed by an enum** takes its members' names as keys and no other: a key that is no member is the error, at the key, as that enum's value would be.
- **The limits above hold**: 16 MiB of text and 128 levels of nesting.
- **The error's `path`** is where the value fell short. It joins the keys from the root with `.` and writes an array's item as `[n]`. A map's key, and any key that is empty or holds `.`, `[`, `]`, `"` or `\`, is written in brackets and quotes, `["key"]`, whose only escapes are `\"` and `\\`. So it reads `[1].reason`, `items[0].id` or `[0]["日本"]` for a map's key, and `""` for the root and for text that is not JSON or is over a limit. Its **`message`** says why, as a typed reply's misfit does without its lead: `[1].reason is missing, not a string`, `[0].seats is 1.5, not an int`, `invalid JSON: EOF while parsing a value at line 1 column 5`.
- A call opens no node in the run tree.

**Encoding.** `json.encode(value)` writes a value as JSON text, so a job that posts to an API passes `json.encode(row)` rather than quoting and escaping each field itself.

- **`value` is JSON data**, the set `json.decode` reads and a typed reply takes (§7.4): `str`, `int`, `float`, `bool`, an enum, a struct, or a `list`, `map` or `T?` of them. Anything else, a duration, a proc, an agent, a handle, an `afkd` value, or a `time.Time`, is a load error at the value. A `nil`, `[ ]` or `{}` written as the value has no type to write, so it is an error, as anywhere no type is expected (§2.11).
- **It cannot fail**, so it returns one value and no error (§14.1).
- **A struct** is an object of its fields in declaration order, a field that holds `nil` written `null`, never left out. **A map** is an object with its keys in byte-wise order, as `map.keys` gives them. **An enum** is its member's name as a string, and a member that carries values an object of its one key, holding its one value or an object keyed `"0"`, `"1"` and on for several, as a typed reply's (§7.4). **`nil`** is `null`.
- **An `int`** is written whole. **A `float`** is written in the shortest form that reads back as the same number, always with a fraction or an exponent: `690.0`, `0.1`, `1e+21`.
- **A string** is escaped as RFC 8259 asks and no further: `"` as `\"`, `\` as `\\`, the control characters as `\n`, `\t`, `\r`, `\b`, `\f` or `\u001f`. `/` and every character past ASCII, emoji included, stay as UTF-8.
- **`indent`** is a `bool`. Left out or `false`, the text holds no whitespace at all. `indent=true` writes two spaces per level, one member or item per line, and `": "` after a key; an empty list or object stays `[]` or `{}`. Neither ends the text with a newline.
- **It round-trips.** For every JSON data type `T` and value `v` of it, `json.decode[T](json.encode(v))` gives `v` back, floats included, bit for bit.
- **At load.** Both functions run at load (§5.2), in a constant, a setting, a parameter's default and a proc one of them calls, and give what a run gives: `json.encode` the text a run writes, and `json.decode` the `Ok` or the `Err` a run reads, its structs the ones a literal of them builds. At load `decode` reads its type from its brackets or, in a proc called at load, from the typed local it goes to through `ok(…) ??`. A type that names a type parameter of the proc running, as `T`, `list[T]` or `Box[T]` does in `first[T] :: proc(…)`, is not known at load, and the call that reaches it is an error (§5.2).
- A call opens no node in the run tree.

With `Level :: enum { Low, High }` and `Row :: struct { name: str, level: Level, seats: int? }`, over the text `r` of `[{"name":"Kia — 日本","level":"High","seats":5},{"name":"VW","level":"Low","seats":null}]`, each `Err` written as its error's `path`, then its `message`:

| Call | Gives |
| --- | --- |
| `json.decode[list[Row]](r)` | `Ok([ Row{ name: "Kia — 日本", level: High, seats: 5 }, Row{ name: "VW", level: Low, seats: nil } ])` |
| `json.decode[list[map[str, str]]](r)` | `Err`: `[0]["seats"]`: `[0]["seats"] is a number, not a string` |
| `json.decode[Row?]("null")` | `Ok(nil)` |
| `json.decode[Row]("null")` | `Err`: `""`: `the document is null, not an object` |
| `json.decode[Row]("{\"name\":\"a\",\"level\":\"Low\"}")` | `Ok(Row{ name: "a", level: Low, seats: nil })` |
| `json.decode[Row]("{\"name\":\"a\",\"level\":\"Low\",\"size\":3}")` | `Ok(Row{ name: "a", level: Low, seats: nil })` |
| `json.decode[list[Row]]("[{\"name\":\"a\",\"level\":\"Low\",\"owner\":{\"id\":1}}]")` | `Ok([ Row{ name: "a", level: Low, seats: nil } ])` |
| `json.decode[list[Row]]("[{\"level\":\"Low\"}]")` | `Err`: `[0].name`: `[0].name is missing, not a string` |
| `json.decode[list[Row]]("[{\"name\":\"a\",\"level\":\"Low\",\"seats\":1.5}]")` | `Err`: `[0].seats`: `[0].seats is 1.5, not an int` |
| `json.decode[Level]("\"Urgent\"")` | `Err`: `""`: `the document is "Urgent", not one of "Low", "High"` |
| `json.decode[map[Level, int]]("{\"Low\":1,\"huge\":2}")` | `Err`: `["huge"]`: `["huge"] is "huge", not one of "Low", "High"` |
| `json.decode[Build]("{\"Failed\":{\"0\":\"red\",\"1\":101}}")` | `Ok(Build.Failed("red", 101))`, with `Build :: enum { Queued, Running(int), Failed(str, int) }` |
| `json.decode[Build]("{\"Failed\":{\"0\":\"red\"}}")` | `Err`: `Failed.1`: `Failed.1 is missing, not an int` |
| `json.decode[Build]("\"Merge\"")` | `Err`: `""`: `the document is "Merge", not "Queued", or an object keyed by "Running" or "Failed"` |
| `json.decode[list[int]]("[1, 2")` | `Err`: `""`: `invalid JSON: EOF while parsing a list at line 1 column 5` |

With the same `Level`, `Row` and `Build`, and `row := Row{ name: "Kia — 日本", level: High, seats: nil }`:

| Call | Text |
| --- | --- |
| `json.encode(row)` | `{"name":"Kia — 日本","level":"High","seats":null}` |
| `json.encode(row.seats)` | `null` |
| `json.encode(Build.Failed("red", 101))` | `{"Failed":{"0":"red","1":101}}` |
| `json.encode(Build.Running(2))` | `{"Running":2}` |
| `json.encode(Level.Low)` | `"Low"` |
| `json.encode({ b: 1, B: 2, "日本": 3 })` | `{"B":2,"b":1,"日本":3}` |
| `json.encode([ 690, -1 ])` | `[690,-1]` |
| `json.encode(690.0)` | `690.0` |
| `json.encode(0.1 + 0.2)` | `0.30000000000000004` |
| `json.encode("say \"hi\"\ttab / ✓")` | `"say \"hi\"\ttab / ✓"` |

and `json.encode([ row ], indent=true)` is the text

```text
[
  {
    "name": "Kia — 日本",
    "level": "High",
    "seats": null
  }
]
```

A row read whole, its optional seats `nil` where the answer leaves them out:

```afk
import "ai:claude"
import "std:int"
import "std:json"
import "svc:manual"

Level :: enum { Low, High }

Row :: struct { id: str, title: str, level: Level, seats: int?, labels: map[str, str] }

researcher :: agent(claude)

catalog :: service(manual) {
  // Run every slot on the host, with no jail.
  jail unconfined

  on_run proc(_run) {
    page_ran := $ curl -fsS 'https://catalog.example.com/api/rows?missing=true'
    page := match page_ran {
      Ok(p) => p
      Err(e) => fail("catalog: #{e.message}")
    }
    mut rows: list[Row] = []
    match json.decode[list[Row]](page.stdout) {
      Ok(decoded) => rows = decoded
      Err(err) => fail("catalog: #{err.path}: #{err.message}")
    }
    for row in rows {
      if row.level == High {
        seats := (row.seats ?? 0) |> int.to_str
        match ask researcher("Fill row #{row.id}, #{row.title}: #{seats} seats.") {
          Ok(_) => {}
          Err(e) => fail("researcher: #{e.message}")
        }
      }
    }
  }
}
```

A row posted as JSON, its unset seats written `null`; the body is one argument of the `$` line, however it is quoted:

```afk
import "std:json"
import "svc:manual"

Level :: enum { Low, High }

Row :: struct { id: str, title: str, level: Level, seats: int?, labels: map[str, str] }

catalog :: service(manual) {
  on_run proc(_run) {
    row := Row{
      id: "6ac7",
      title: "Kia Ceed — 日本 ✓",
      level: High,
      seats: nil,
      labels: { fuel: "electric", body: "hatch" },
    }
    body := json.encode(row)
    posted := $ curl -fsS -X POST -H 'Content-Type: application/json' --data #{body} https://catalog.example.com/api/rows
    match posted {
      Ok(_) => {}
      Err(failed) => fail("catalog: #{failed.message}")
    }
  }
}
```

**Errors**

- `expected Row, found result[Row, json.Error]`, for `json.decode[Row](t)` where a `Row` is expected, and `json.decode[list[str]](t) gives one result[list[str], json.Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match json.decode[list[str]](t) { Ok(items) => …; Err(err) => … }`, with the call and the names as written.
- `result[bool, json.Error] values cannot be compared`, for `json.decode[bool](t) == nil` (§2.13).
- `json.Error has no field "<field>"`. Hint: `its fields are message and path`.
- `std namespace json has no member "<name>"`. Hint: the member it is close to, `did you mean "decode"?` for `json.decod`, or else `its members are decode and encode`.
- `json is not imported in this file` (§12.5).
- `json.decode reads JSON data, not a duration`, and for a struct's field `json.decode reads JSON data, and Row.when is a duration`, at the type. Hint: `declare it as str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- `the brackets after json.decode hold the type it reads`, for brackets that spell no type, as in `json.decode[1](text)` (§3.7). Hint: `write a type, as in json.decode[list[Row]](text)`.
- `json.decode has no type to read the text as`, for a call without brackets whose value goes to no typed local through `ok(…) ??`, as in `rows := ok(json.decode(text)) ?? [ ]` or `r: result[Row, json.Error] = json.decode(text)`, at the callee. Hint: `write it in brackets, json.decode[list[Row]](text), or give the local it goes to a type: rows: list[Row] = ok(json.decode(text)) ?? [ ]`.
- `unknown type "Rwo"`, for a type in the brackets that names nothing, and `unknown type "n"` for a local's name there. Hint: `did you mean "Row"?`, as for any written type (§2.1).
- `json.decode takes 1 positional argument`, for a second argument, as in `json.decode(text, list[Row])`. Hint: `remove the extra argument`.
- `json.encode writes JSON data, not a duration`, and for a struct's field `json.encode writes JSON data, and Row.when is a duration`, at the value. Hint: `declare it as str, int, float, bool, an enum, a struct, or a list, map or optional of them`.
- `fail never returns, so it has no value to bind`, for `json.encode(fail("…"))`. Hint: `call it on a line of its own: fail("…")`.
- `2 names, but json.encode(row) gives 1 value`, for `text, err := json.encode(row)`. Hint: `give one name per value; _ drops one`.
- `indent is named-only`, for `json.encode(row, true)`. Hint: `pass it by name: indent=true`.

### 14.11 `io`

| Signature | Does | At load |
| --- | --- | --- |
| `io.read_line(prompt := "") -> str?` | shows `prompt`, then reads one line the user types; `nil` at the end of input | no |
| `io.print(text: str)` | writes `text` to stdout as it is | no |
| `io.println(text := "")` | writes `text` and a newline to stdout | no |
| `io.eprintln(text := "")` | writes `text` and a newline to stderr | no |

- **The prompt goes to stderr**, as it is, with no newline added, so a script's stdout stays clean when it is piped. With no prompt, or `""`, nothing is written.
- **The line comes from stdin**, a terminal or a pipe alike, so `echo main | afk do_something.afk` answers it. It comes back without its `\n` or `\r\n`, and a `\r` anywhere else is kept. A last line with no newline is still a line. Bytes that are not UTF-8 read as U+FFFD.
- **The end of input is `nil`**: Ctrl-D at the start of a line, or a pipe that is closed or used up. An empty line is `""`, not `nil`. A read error counts as the end of input.
- **Only the line is read.** stdin is read a byte at a time, so a command after the call reads what follows the line: `$ cat` after one `io.read_line()` prints the lines after the first.
- **A service run has no user.** No terminal stands behind a service, so in a service run `io.read_line` is `nil` at once. It writes no prompt and never reads the daemon's stdin, and the code meets it as the end of input. Whether a call is reached from a service is known only when it runs, so this is not a load error, and like every call it never fails the run by itself (§4.13).
- **Ctrl-C** while it waits stops the script as any interrupt does (§18.3): the call is `nil`, and the run stops at its next statement.
- It opens no node in the run tree and narrates nothing, so no step's line lands inside its prompt.

```afk
import "std:io"

main :: proc() {
  name := io.read_line("branch to review: ") ?? ""
  if name == "" { fail("no branch given") }
  $ git fetch origin #{name}
}
```

`io.print`, `io.println` and `io.eprintln` write to the user without starting a shell, so text that looks like shell syntax is written as it is.

- **One `str` argument.** String interpolation does the formatting, so there is no format string and no variadic call. `io.print` needs its text. `io.println()` alone writes an empty line, and `io.eprintln()` does the same on stderr.
- **Streams.** `io.print` and `io.println` write to stdout, `io.eprintln` to stderr. Each call is written at once, never buffered, so the lines land among a `$` line's output in the order they ran.
- **In a script** they write to the terminal byte for byte (§18.3): `io.print("name: ")` leaves the line open.
- **In a service run** they write where a `$` line's output goes: the run's `run.log` and `afk top`. Each line is tagged `[io]`, or `[io:err]` from `io.eprintln`, as a command's lines are tagged with its name. A text is split into its lines there, and a last line with no newline is ended, so it never runs into the next line of the log.
- **A closed stdout ends a script quietly.** When stdout is gone, as for a script piped into `head`, the print that cannot write ends the script there with exit 0. Nothing is printed, every open `with` scope tears down, and the scratch directory is removed as when `main` returns. A closed stderr is dropped, and the run goes on. A service run never ends this way: like every call, a print never fails the run by itself (§4.13).
- They return nothing, so each is a statement of its own.
- They open no node in the run tree and narrate nothing.

```afk
import "std:int"
import "std:io"

main :: proc(args: list[str]) {
  io.println("reviewing #{int.to_str(len(args))} branches")
  for branch in args {
    io.println("- #{branch}")
  }
  io.eprintln("done")
}
```

**Errors**

- `expected str, found str?`, for `s: str = io.read_line()`. Hint: `io.read_line() may be nil: give a fallback with io.read_line() ?? …, or copy it into a local and check that: x := io.read_line(), then if x != nil { … }`.
- `expected str, found int`, with the note `parameter prompt of io.read_line takes a str`, for a prompt of another type.
- `missing argument text of io.print`, for `io.print()`.
- `expected str, found int`, with the note `parameter text of io.println takes a str`, for a text of another type.
- `io.println returns nothing, so it is a statement only`, for `x := io.println("a")`. Hint: `call it on a line of its own`.
- `io.eprintln takes 1 positional argument`, for a second argument. Hint: `remove the extra argument`.
- `std namespace io has no member "<name>"`. Hint: the member it is close to, `did you mean "read_line"?` for `io.readline` and `did you mean "println"?` for `io.printline`, or else `its members are read_line, print, println and eprintln`.
- `unknown name "read_line"`, for a bare `read_line(…)`. Hint: `read_line is in std:io: io.read_line`, with the file's `as` name for `std:io`. A bare `print`, `println` or `eprintln` reads the same, its hint naming it: `unknown name "println"`, hint `println is in std:io: io.println`.
- `io is not imported in this file` (§12.5).

### 14.12 `os`

| Signature | Does | At load |
| --- | --- | --- |
| `os.platform() -> str` | the system afkd was built for: `"linux"`, `"macos"` or `"windows"` | yes |
| `os.hostname() -> str` | the machine's name | yes |
| `os.which(name: str) -> str?` | the path of program `name` on `PATH`; `nil` when it is not there | no |

- **The platform** is fixed when afkd is built. On a system other than those three it is that system's own lowercase name, such as `"freebsd"`.
- **The name** is the one `uname -n` prints. It is not looked up in DNS, so it is not a fully qualified name. Bytes that are not UTF-8 read as U+FFFD.
- **`os.which` looks in the directories of `PATH` in order**, and gives the first `<dir>/<name>` that is a regular file with an execute bit, a symlink followed to check it. The path comes back as the directory and the name joined: it is not made canonical, and a symlink is not resolved. An empty or relative `PATH` entry is skipped, since it would resolve against the daemon's working directory, not the run's.
- **It is `nil`** when no directory holds the program, when `name` is `""` or holds a `/`, since it looks up program names on `PATH` only, and when the path it finds is not UTF-8.
- **It searches the `PATH` a `$` line in the same place would**: the one a service's `env` setting or an `env.vars` block sets (§14.5), else the `PATH` of the process the code runs in: the daemon's own, and in a jailed block the jail's, which is the daemon's if the jail's `env` lists it. `env.get` never sees the first, but `os.which` answers whether a command will find the program. In a jailed block it searches the files the jail binds, so a program the jail does not bind is `nil`. It is `nil` too when there is no `PATH` to search: inside a jail whose `env` passes none, and where the config sets none, while a `$` line there searches only the shell's own default, `/usr/bin` and `/bin` among it, so a program there can be found by a command and not by `os.which` (§8.1).
- **None of the three can fail**, so none returns an error. They read the host the code runs on, in a jailed block the jail's view of it, `os.hostname()` giving `afkd-jail` there (§8.2), and they open no node in the run tree. In a proc a constant calls at load, `os.platform` and `os.hostname` read the machine that loads the config (§5.2).

```afk
import "std:os"

main :: proc() {
  if os.which("rsync") == nil {
    fail("rsync is not installed on #{os.hostname()}")
  }
  $ rsync -a ./site/ backup:/srv/site/
  mut opener := "xdg-open"
  if os.platform() == "macos" { opener = "open" }
  $ #{opener} "rapport — 日本.html"
}
```

**Errors**

- `missing argument name of os.which`, for `os.which()`.
- `expected str, found int`, with the note `parameter name of os.which takes a str`, for a name of another type, such as `os.which(42)`. Hint: `write "42"` for that literal.
- `expected str, found str?`, for `s: str = os.which("git")`. Hint: `os.which("git") may be nil: give a fallback with os.which("git") ?? …, or copy it into a local and check that: x := os.which("git"), then if x != nil { … }`.
- `<function> takes 0 positional arguments`, for an argument to `os.platform` or `os.hostname`: `os.platform takes 0 positional arguments` and `os.hostname takes 0 positional arguments`. Hint: `remove the extra argument`.
- `std namespace os has no member "<name>"`. Hint: the member it is close to, `did you mean "hostname"?` for `os.hostnme`, or else `its members are platform, hostname and which`.
- `os.platform is a function`, for `os.platform` read without a call. Hint: `call it: os.platform(…)`.
- `unknown name "hostname"`, for a bare `hostname()`. Hint: `hostname is in std:os: os.hostname`, with the file's `as` name for `std:os`. A bare `platform` or `which` reads the same, its hint naming it.
- `os is not imported in this file` (§12.5).

### 14.13 Checksums

`str.sha256(text)` (§14.19) and `fs.sha256(path)` (§14.3) give SHA-256 checksums, so a job that skips unchanged work needs no `sha256sum`.

- **The digest** is what `sha256sum` prints: 64 lowercase hex digits.
- **`str.sha256` hashes the string's bytes exactly**, with nothing added. So `str.sha256("abc")` is `printf %s abc | sha256sum`, not `echo abc | sha256sum`, whose line ends in a newline.
- **`fs.sha256` reads the file in pieces** and hashes each piece as it comes, so a file of any size is never held in memory whole.
- **It hashes the file's bytes, not its text**, so a binary or non-UTF-8 file is fine: unlike `fs.read_file`, it has no `not UTF-8 text` error.
- **The path is relative to the current directory**, as `fs`'s paths are (§14.1). The error's `path` is the path as the call was given it.
- **Its error is an `fs.Error`**, whose `message` is the bare reason, as `fs.read_file`'s is: `no such file`, `permission denied`, `is a directory`, or the host's own text. A file it cannot read is an `Err`.
- **`str.sha256` cannot fail**, so it returns no error. `fs.sha256` returns a result, read with `match` or `ok(…) ??` (§4.13). Neither opens a node in the run tree.

```afk
import "std:fs"
import "std:str"

main :: proc() {
  diff := $ git diff origin/master
  text := match diff {
    Ok(out) => out.stdout
    Err(e) => fail("git diff: #{e.message}")
  }
  key := text |> str.sha256
  seen := fs.read_file(".reviewed") |> ok ?? ""
  if key == seen { return }
  match fs.sha256("dist/site — 日本.tar") {
    Ok(archive) => $ echo reviewing #{key} for #{archive}
    Err(err) => fail("cannot hash #{err.path}: #{err.message}")
  }
  _ = fs.write_file(".reviewed", key)
}
```

**Errors**

- `missing argument text of str.sha256`, for `str.sha256()`, and `missing argument path of fs.sha256`, for `fs.sha256()`.
- `expected str, found int`, with the note `parameter text of str.sha256 takes a str`, for a text of another type, such as `str.sha256(42)`. Hint: `write "42"` for that literal.
- `expected str, found result[str, fs.Error]`, for `fs.sha256(p)` where a string is expected, and `fs.sha256(p) gives one result[str, fs.Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match fs.sha256(p) { Ok(digest) => …; Err(err) => … }`.
- `result[str, fs.Error] values cannot be compared`, for `fs.sha256(p) == nil` (§2.13).
- `std namespace str has no member "sha265"`, for `str.sha265`, and `std namespace fs has no member "sha265"`, for `fs.sha265`. Hint: `did you mean "sha256"?`.
- `str.sha256 is a function`, for `str.sha256` read without a call. Hint: `call it: str.sha256(…)`.
- `fs.Error has no field "code"`. Hint: `its fields are message and path`.
- `unknown name "sha256"`, for a bare `sha256(…)`. Hint: `sha256 is in std:str: str.sha256`, with the file's `as` name for `std:str`. `fs` holds a `sha256` too, but a bare call reads as a text's digest, so the hint names `str.sha256` alone, whatever the file imports.
- `str is not imported in this file` and `fs is not imported in this file` (§12.5).

### 14.14 `re`

| Signature | Does | At load |
| --- | --- | --- |
| `re.match(s: str, ~pattern: str) -> result[bool, re.Error]` | whether `pattern` matches anywhere in `s`; or the error of why the pattern is invalid | yes |
| `re.find_all(s: str, ~pattern: str) -> result[list[str], re.Error]` | every match in `s`, or its first group's text when the pattern has a group; or the error of why the pattern is invalid | yes |
| `re.replace(s: str, ~pattern: str, ~replacement: str) -> result[str, re.Error]` | `s` with every match replaced, `$1` naming a group; or the error of why the pattern is invalid | yes |

- **The syntax** is that of Rust's `regex` crate, and it is Unicode-aware: `.`, `\w` and `\d` take any Unicode character, letter or digit, `[0-9]` takes the ASCII digits only, and `(?i)`, `(?m)`, `(?s)` and `(?x)` set flags. A `"…"` string writes a backslash as `\\` (§1.8), so the pattern `\d+` is written `"\\d+"`.
- **Linear time.** A match takes time linear in the length of `s`, whatever the pattern, so no pattern can hang a run. There are no backreferences and no look-around, which only a backtracking engine runs, so a pattern with one is invalid.
- **A search.** `re.match` is `true` when the pattern matches anywhere in `s`. `^` and `$` anchor it to the start and the end of `s`, or of each line under `(?m)`.
- **Matches** are found from left to right and never overlap. `re.find_all` gives each whole match, or, when the pattern has a capturing group, each match's group 1, `""` in a match the group took no part in. `(?:…)` groups without capturing. An empty match counts only where no other match covers it: `re.find_all("baaac", pattern="a*")` is `["", "aaa", ""]`.
- **Replacement.** `re.replace` replaces every match. In `replacement`, `$1` and `${1}` write group 1's text, `$name` and `${name}` that of the group `(?P<name>…)` names, and `$$` writes a `$`. A group that does not exist, or took no part, writes nothing. The name after `$` is read as far as it goes, so `$1a` names a group `1a`: write `${1}a`. Nothing else in `replacement` is special.
- **A pattern written as a literal is checked at load**: a string literal with no interpolation, in parentheses or not. An invalid one is a load error at the literal, with the message the call would give. A pattern made at run time, from a constant, a local or an interpolation, is checked when the call runs, and an invalid one is the call's error.
- **The error's `message`** is `invalid pattern "<pattern>" at character <n>: <what>`, `<n>` counting characters from 1 in the pattern as shown, where a line break or a tab is written `\n` or `\t`, or `the pattern compiles past the 10 MiB size limit` for a pattern such as `\w{1000}{1000}`, whose compiled form outgrows 10 MiB. The call gives it as its `Err`.
- Each returns a result, read with `match` or `ok(…) ??` (§4.13).
- A pattern is compiled on every call, and nothing is kept between calls. A call opens no node in the run tree.

```afk
import "std:re"

main :: proc() {
  log := $ git log --format=%s origin/main..HEAD
  subjects := match log {
    Ok(out) => out.stdout
    Err(e) => fail("git log: #{e.message}")
  }
  match re.find_all(subjects, pattern="(?i)\\bproj-(\\d+)\\b") {
    Ok(ids) => {
      for id in ids {
        $ echo closes PROJ-#{id}
      }
    }
    Err(err) => fail(err.message)
  }
  if re.match(subjects, pattern="(?m)^\\w+(\\([^)]*\\))?!:") |> ok ?? false {
    $ echo a breaking change — 日本 ✓
  }
  title := re.replace(subjects, pattern="^(\\w+)\\(([^)]*)\\): ", replacement="$2: ") |> ok ?? ""
  $ echo #{title}
}
```

**Errors**

- `invalid pattern "<pattern>" at character <n>: <what>`, at a literal pattern, such as `invalid pattern "日本(語" at character 3: unclosed group`. The hint fits the syntax error. For a character the pattern reads as syntax, an unclosed or unopened group or class, a `{` left open or a repetition with nothing to repeat, it is `escape a character the pattern reads as syntax to match it as itself: "\\(" matches (`. An unknown flag, `invalid pattern "(?z)x" at character 3: unrecognized flag`, has the hint `the flags are i, m, s, x, R, U and u: "(?i)" ignores case`. A group name with a character a name cannot hold, `invalid pattern "(?P<1x>a)" at character 5: invalid capture group character`, or an empty one, has `a group name is a letter or _, then any letters, digits, _, ., [ and ]: "(?P<x1>a)"`. A name two groups share, `invalid pattern "(?P<n>a)(?P<n>b)" at character 13: duplicate capture group name`, has `give each group a name of its own: "(?P<n>a)(?P<m>b)"`. A count range written high to low, `invalid pattern "x{2,1}" at character 2: invalid repetition count range, the start must be <= the end`, has `write the smaller count first: "x{1,2}"`. An unknown escape, `invalid pattern "\q" at character 1: unrecognized escape sequence`, has `write a backslash as "\\\\" to match it, or use an escape the syntax knows, such as "\\d" for a digit`. Any other syntax error, such as `invalid pattern "(?ii)x" at character 4: duplicate flag`, has no hint: its message names the fault. For a backreference or look-around, such as `invalid pattern "(\w+) \1" at character 7: backreferences are not supported`, the hint is `re runs in linear time and has no backreferences or look-around: match the parts separately and compare them in code`. An unknown class, `invalid pattern "\p{Klingon}" at character 1: Unicode property not found`, has no hint.
- `the pattern compiles past the 10 MiB size limit`, at a literal pattern. Hint: `a counted repetition compiles to a copy per count: repeat less, or match in steps`.
- `missing argument s of re.match`, for `re.match(pattern="^fix")`, and `missing argument replacement of re.replace` for a replacement left out.
- `expected str, found int`, with the note `parameter pattern of re.find_all takes a str`, for a pattern of another type, such as `re.find_all(s, pattern=42)`. Hint: `write "42"` for that literal.
- `re.match takes 1 positional argument`, for a second one, such as `re.match(s, 7, pattern="x")`. Hint: `its named-only parameter is pattern, which does not take an int`, and the note is the signature. A `str` second argument, as in `re.match("^v\\d+", line)`, is `pattern is named-only` at `line`, with the hint `pass it by name: pattern=line` and the signature as the note, and the call also reports `missing argument pattern of re.match`.
- `expected bool, found result[bool, re.Error]`, for `re.match(…)` where its answer is expected, and `re.find_all(…) gives one result[list[str], re.Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match re.find_all(…) { Ok(found) => …; Err(err) => … }`, with the call and the names as written.
- `result[bool, re.Error] values cannot be compared`, for `re.match(…) == nil`, and `cannot interpolate a result[str, re.Error]` for `#{re.replace(…)}` (§2.13).
- `re.Error has no field "<field>"`. Hint: `its fields are message`.
- `std namespace re has no member "<name>"`. Hint: the member it is close to, `did you mean "match"?` for `re.matches`, or else `its members are match, find_all and replace`.
- `re.match is a function`, for `re.match` read without a call. Hint: `call it: re.match(…)`.
- `unknown name "find_all"`, for a bare `find_all(…)`. Hint: `find_all is in std:re: re.find_all`, with the file's `as` name for `std:re`. A bare `match` reads the same, its hint naming it. A bare `replace(…)` hints `replace is in std:re: re.replace` in a file that imports `std:re` and not `std:str`, `replace is in std:str: str.replace` in one that imports only `std:str`, and `replace is in std:re and std:str: re.replace or str.replace` in one that imports neither.
- `re is not imported in this file` (§12.5).

### 14.15 `math`

| Signature | Does | At load |
| --- | --- | --- |
| `math.round(x: float, ~places := 0) -> float` | `x` rounded half away from zero to `places` decimals | yes |
| `math.floor(x: float) -> float` | the greatest whole number not above `x` | yes |
| `math.ceil(x: float) -> float` | the least whole number not below `x` | yes |
| `math.abs(x) -> int or float` | `x` without its sign, an `int` for an `int` and a `float` for a `float` | yes |
| `math.pow(x: float, y: float) -> float` | `x` to the power `y` | yes |
| `math.min(xs) -> int or float` | the least item of a `list[int]` or a `list[float]`, the first of equals | yes |
| `math.max(xs) -> int or float` | the greatest item of a `list[int]` or a `list[float]`, the first of equals | yes |
| `math.sum(xs) -> int or float` | the items of a `list[int]` or a `list[float]` added from left to right; `0` or `0.0` when it is empty | yes |

- **`round`, `floor`, `ceil` and `pow` take floats.** Nothing converts an int to a float by itself (§3.2), and an int needs no rounding. `int(math.floor(x))` gives an int back.
- **The result follows the argument.** `math.abs(-3)` is an `int` and `math.abs(-2.5)` a `float`. `math.min`, `math.max` and `math.sum` give their list's item type, so the sum of a `list[float]` is a `float`.
- **`round` is half away from zero, on the decimal the float is written as** (§1.8), not on the double just below it. So `math.round(2.675, places=2)` is `2.68`, `math.round(1.005, places=2)` is `1.01` and `math.round(-2.5)` is `-3.0`. A float that shows no more than `places` decimals is returned as it is.
- **No `-0.0`.** `round`, `floor` and `ceil` give `0.0` where the result is zero, so `math.ceil(-0.5)` and `math.round(-0.004, places=2)` are `0.0`.
- **`sum` adds from left to right, as `+` does** (§3.2), with `+`'s rounding: `math.sum([ 0.1, 0.2 ])` is `0.30000000000000004`. So money is best kept as whole öre in an `int`, and rounded only to show it. A partial sum past the range fails the run, even where a later item would bring it back. An empty list sums to `0`, or `0.0` for a `list[float]`.
- **`min` and `max` give the first of equal items.** An empty list has neither, so it fails the run.
- **No math function returns an error.** Each failure fails the run (§4.13), with the messages below. A result too small for a float is `0.0`, which is no failure. A call opens no node in the run tree.

```afk
import "std:float"
import "std:int"
import "std:math"

main :: proc() {
  oere := [1250, 87, 3, 4999]
  total := math.sum(oere)
  kronor := math.round(float(total) / 100.0, places=2)
  $ echo spent #{float.to_str(kronor)} kr — 日本 ✓, the dearest run #{int.to_str(math.max(oere))} öre
  ratios := [0.25, 1.5, 0.75]
  $ echo spread #{float.to_str(math.max(ratios) - math.min(ratios))}, drift #{float.to_str(math.abs(-0.125))}
  $ echo grows to #{float.to_str(math.pow(1.05, 10.0))}, pages #{int.to_str(int(math.ceil(float(total) / 50.0)))}
}
```

**Errors**

- `expected float, found int`, with the note `parameter x of math.floor takes a float`, for an int passed to `round`, `floor`, `ceil` or `pow`, such as `math.floor(3)`. Hint: `write 3.0` for that literal.
- `expected an int or a float, found str`, for `math.abs("3")`. For an `int?`, the hint says to check it for `nil` first.
- `expected a list[int] or a list[float], found list[str]`, for `math.sum([ "a", "b" ])`, and `cannot infer the item type of an empty list` for `math.sum([])`.
- `expected float, found int`, for an int result where a float is wanted, such as `w: float = math.abs(-3)`. Hint: `write float(math.abs(-3))`.
- `missing argument y of math.pow`, for `math.pow(2.0)`, and `missing argument x of math.round`, for `math.round()`.
- `places is named-only`, for `math.round(2.5, 1)`. Hint: `pass it by name: places=1`. And `expected int, found float`, for `math.round(2.5, places=1.0)`.
- `math.pow takes 2 positional arguments`, for a third argument. Hint: `remove the extra argument`.
- `std namespace math has no member "<name>"`. Hint: the member it is close to, `did you mean "round"?` for `math.rond` and `did you mean "sum"?` for `math.summ`, or else `its members are round, floor, ceil, abs, pow, min, max and sum`.
- `math.abs is a function`, for `math.abs` read without a call. Hint: `call it: math.abs(…)`.
- `unknown name "round"`, for a bare `round(…)`. Hint: `round is in std:math: math.round`, with the file's `as` name for `std:math`. A bare `sum` or any other member reads the same, its hint naming it.
- `math is not imported in this file` (§12.5).
- Fails the run: `math.min: the list is empty` and `math.max: the list is empty`; `math.sum: integer overflow` and `math.sum: float overflow`; `math.abs: integer overflow`, for `-9223372036854775808`; `math.pow: <x> to the power <y> is not a real number`, for a negative `x` and a fractional `y`, such as `math.pow: -8.0 to the power 0.5 is not a real number`; `math.pow: float overflow`, for a result too large for a float; `math.pow: division by zero`, for a zero `x` and a negative `y`; and `math.round: places cannot be negative, found <n>`.

### 14.16 `csv`

| Signature | Does | At load |
| --- | --- | --- |
| `csv.decode(text: str, ~sep := ",") -> result[list[map[str, str]], csv.Error]` | each row after the header as a map from the header's names to its fields; or the error of where the text is not CSV | yes |
| `csv.decode_rows(text: str, ~sep := ",") -> result[list[list[str]], csv.Error]` | every row as its fields, the first row included; or the error of where the text is not CSV | yes |
| `csv.encode(rows: list[list[str]], ~sep := ",") -> str` | the rows as CSV text, each ending in `\n`, a field quoted where it holds the separator, a `"`, a `\r` or a `\n` | yes |

- **The text is RFC 4180's.** A field is quoted or not. A quoted field may hold the separator, a line break and `""` for each `"`, and its text is kept as written, a `\r\n` inside it included. A row ends at `\n` or `\r\n`, and a lone `\r` is data. A final line break adds no row. Spaces are data, so ` "a"` is an unquoted field with a stray `"` in it. A leading UTF-8 byte order mark is dropped.
- **Every field is a `str`.** `int.from_str` reads a number out of one (§14.9).
- **`csv.decode` reads the first row as the header**, and maps each later row's fields to the header's names. `csv.decode_rows` gives every row, the header too. A call's result type never depends on an argument's value, so the two are functions of their own.
- **Empty text has no rows.** `""` decodes to `Ok([])`, and so does a header alone in `csv.decode`.
- **A line with nothing on it is a row of one empty field.** In a file of several columns it is the field-count error, so no row drops out unseen.
- **The error is a `csv.Error`** (§2.9). Its `line` and `column` are ints from 1, where the fault starts. `line` counts the text's lines, a line break inside quotes included, and `column` counts characters on that line. Its `message` says where and what, so `fail(err.message)` alone names the place. The first fault in the text is the one reported, as the decoder's `Err`.
- **A text over 16 MiB is refused before it is read**, as `json`'s is (§14.10).
- **`csv.encode` cannot fail**, so it returns no error. It ends each row with `\n`. It quotes a field that holds the separator, a `"`, a `\r` or a `\n`, and doubles each `"` inside it. It also quotes the text's first field when that field starts with a byte order mark, which a reader would drop.
- **`csv.decode_rows(csv.encode(rows))` gives `rows` back** for every `rows` that `csv.decode_rows` can return: one or more rows of the same number of fields. A row of no fields is written as an empty line, which reads back as one empty field.
- **The separator is one character other than `"`, `\r` and `\n`**: `","` by default, and `";"`, `"\t"` or `"日"` as well. Written as a literal, a string literal with no interpolation, in parentheses or not, an invalid one is a load error at the literal. Made at run time, from a constant, a local or an interpolation, an invalid one fails the run.
- **Each decoder returns a result**, read with `match` or `ok(…) ??` (§4.13). A call opens no node in the run tree.

```afk
import "std:csv"
import "std:fs"
import "std:int"
import "std:io"
import "std:list"

main :: proc() {
  text := fs.read_file("priser — 日本.csv") |> ok ?? fail("cannot read priser — 日本.csv")
  mut prices: list[map[str, str]] = []
  match csv.decode(text, sep=";") {
    Ok(rows) => prices = rows
    Err(bad) => fail("priser — 日本.csv: #{bad.message}")
  }
  gone := csv.decode_rows(fs.read_file("utgått.csv") |> ok ?? "") |> ok ?? []
  skip := gone |> list.map(proc(row) { row[0] ?? "" })
  mut report := [["vara", "öre"]]
  mut total := 0
  for row in prices {
    name := row["vara"] ?? ""
    match (row["öre"] ?? "") |> int.from_str {
      Ok(oere) => {
        if !(skip |> list.contains(name)) {
          total = total + oere
          list.push(mut report, [name, oere |> int.to_str])
        }
      }
      Err(nan) => fail("#{name}: #{nan.message}")
    }
  }
  list.push(mut report, ["totalt", total |> int.to_str])
  io.print(csv.encode(report))
}
```

**Errors**

- `invalid separator "<sep>": the separator is one character other than a quote or a line break`, at a literal separator, such as `invalid separator ";;": …` for `sep=";;"`, with the separator written as a `"…"` string, so `"\n"` for a line break. Hint: `write one character, such as ";" or "\t"`.
- `missing argument text of csv.decode`, for `csv.decode()`, and `missing argument rows of csv.encode`, for `csv.encode()`.
- `expected list[list[str]], found str`, with the note `parameter rows of csv.encode takes a list[list[str]]`, for rows of another type, such as `csv.encode("a;b")`. For a `list[str]` local `names`, the hint is `write [ names ]`.
- `expected str, found int`, with the note `parameter sep of csv.decode_rows takes a str`, for `sep=1`. Hint: `write "1"`.
- `sep is named-only`, for a separator passed by position, such as `csv.decode(text, ";")`. Hint: `pass it by name: sep=";"`.
- `expected list[map[str, str]], found result[list[map[str, str]], csv.Error]`, for `csv.decode(…)` where its rows are expected, and `csv.decode_rows(…) gives one result[list[list[str]], csv.Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match csv.decode_rows(…) { Ok(rows) => …; Err(err) => … }`, with the call and the names as written.
- `result[list[map[str, str]], csv.Error] values cannot be compared`, for `csv.decode(…) == nil` (§2.13).
- `csv.Error has no field "<field>"`. Hint: `its fields are message, line and column`.
- `expected str, found int`, for `column: str = err.column`. Hint: `write int.to_str(err.column)`.
- `std namespace csv has no member "<name>"`. Hint: the member it is close to, `did you mean "decode"?` for `csv.decod`, or else `its members are decode, decode_rows and encode`.
- `csv.decode is a function`, for `csv.decode` read without a call. Hint: `call it: csv.decode(…)`.
- `unknown name "decode"`, for a bare `decode(…)`. Hint: `decode is in std:csv: csv.decode`, with the file's `as` name for `std:csv`, or `decode is in std:json and std:csv: json.decode or csv.decode` in a file that imports neither `std:csv` nor `std:json`. A bare `encode` reads the same, its hint `encode is in std:json and std:csv: json.encode or csv.encode` in a file that imports neither, and a bare `decode_rows` names `csv.decode_rows` alone: `decode_rows is in std:csv: csv.decode_rows`.
- `csv is not imported in this file` (§12.5).
- The call's error, a `csv.Error` whose `message` starts with where: `line 3, column 7: a quoted field is not closed`, at the opening quote; `line 2, column 3: a stray " in an unquoted field; quote the whole field and write "" for each "`; `line 2, column 4: a stray " in a quoted field; write "" for a " inside it`, for a closing quote followed by anything but the separator, a line break or the end; `line 4, column 1: the row has 2 fields, where the first row has 3`; and, from `csv.decode` only, `line 1, column 5: header field 2 is empty` and `line 1, column 9: header field 3 repeats "id" from line 1, column 1`. A text over 16 MiB is `the text is <n> bytes, over the 16 MiB limit`, at line 1, column 1.
- Fails the run: `csv.decode: invalid separator ";;": the separator is one character other than a quote or a line break`, for a separator made at run time, and the same for `csv.decode_rows` and `csv.encode`.

### 14.17 `net`

| Signature | Does | At load |
| --- | --- | --- |
| `net.http_get(url: str, ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a `GET` of `url`; or the error of why no answer came | no |
| `net.http_post(url: str, body: str, ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a `POST` of `body` to `url`, sent as JSON when it parses as JSON; or the error of why no answer came | no |
| `net.http_request(method: str, url: str, ~body := "", ~headers: map[str, str] = { }, ~timeout := 30s) -> result[net.Http_Response, net.Http_Error]` | the response to a request of any `method` to `url`; or the error of why no answer came | no |

- **A `net.Http_Response`** has the fields `status`, an `int`, `headers`, a `map[str, str]`, and `body`, a `str`. It does not compare and does not interpolate, as `webhook.Request` does not.
- **A status of 400 or more is a response, not an error.** A 404 or a 500 gives `Ok` of its response, so the caller reads `resp.status`. The `net.Http_Error` is only for a request that got no answer.
- **A request that got no answer is an `Err`**, and holds no response.
- **The method** is upper-cased, so `net.http_request("patch", …)` sends `PATCH`. Any method is sent, `PURGE` and `REPORT` too.
- **The body.** `net.http_post` always sends its body. `net.http_request` sends `body` unless it is `""`, and then sends no body and no content type. `net.http_get` sends none.
- **The content type.** A body that parses as one JSON value, an object, an array, a string, a number, `true`, `false` or `null`, goes out with `content-type: application/json`, and any other with `text/plain; charset=utf-8`. A `content-type` header the call gives, in any case, is sent as given instead.
- **Headers** are sent as given. The `User-Agent` is `afkd/<version>` unless a header sets one. A response's header names are lower-case, and a header sent more than once has its values joined with `", "` in the order they came.
- **The URL** is sent as written, with each space and each byte of a character past ASCII percent-encoded, so `/rader/日本?q=a b` goes out as `/rader/%E6%97%A5%E6%9C%AC?q=a%20b`. The first of `ALL_PROXY`, `HTTPS_PROXY` and `HTTP_PROXY` in the environment the call runs in that names a proxy is used, lower-case spellings too, except for a host `NO_PROXY` lists. Outside a jail that is the daemon's environment. In a jailed block it is the jail's, whose proxy variables name the proxy of its own network list (§8.1).
- **The body read** is decoded as UTF-8, a byte that is not one read as U+FFFD, so a body that is not text is still a response. A body over 16 MiB (16 777 216 bytes), after any decompression, is an error, as `json`'s text limit is (§14.10).
- **Redirects** are followed, at most 10 of them, and an 11th is an error. A 301, 302 or 303 is followed as a `GET`, a `HEAD` staying one. A 307 or 308 keeps the method, and one answering a `POST`, `PUT`, `PATCH` or `DELETE` is the error `redirect failed`, since its body is not sent again.
- **`timeout`** bounds the whole call, redirects and the body included: `30s` by default, and `0s` gets no answer at all. A negative timeout fails the run.
- **The jail's network holds** (§8.2). The call first checks the URL's host and port against the network list of every jail it runs in, and checks each redirect before it follows it. Where every list names them, or outside any jail, it sends: from the jail's own process in a jailed block, a name through the jail's proxy and the loopback, where a list names it, direct. Anywhere else it sends nothing and gives an `Err` of a `net.Http_Error` that names the jail whose list does not name them. The loopback, as `localhost`, `127.0.0.1`, `[::1]` or a `.localhost` name, is named only as an entry names it. The check reads the URL's name, not where a resolver sends it: outside a jail a listed name that resolves to the loopback is reached, and in a jailed block it is refused, since the jail's proxy resolves the name itself and turns a loopback away.
- **Each call is a node of the run tree**, labelled as the call is written, as `net.http_get("https://api.acme.example/v1/cards")`, and, once an answer comes, its status after it, as `… 200` (§17.7). The `headers` are `{…}` in the label, so a credential sent as a header never shows, and the password of a URL's userinfo is `***` (`https://user:***@host/`, a userinfo with no password `https://***@host/`); a credential written into the path or query shows, so send it as a header. A status of 400 or more, and a call with no answer, are failed nodes, though the call's result is a value the code reads (§4.13).
- Each call returns a result, read with `match` or `ok(…) ??` (§4.13).

A script that lists a ticket API's open tickets and comments on one with the count:

```afk
import "std:env"
import "std:int"
import "std:io"
import "std:json"
import "std:net"

API :: "https://api.acme.example"

Ticket :: struct { id: int, title: str }

Ticket_Page :: struct { items: list[Ticket] }

main :: proc() {
  token := env.get("ACME_TOKEN") ?? fail("ACME_TOKEN is unset")
  auth := { authorization: "Bearer #{token}", accept: "application/json" }
  mut tickets: list[Ticket] = []
  match net.http_get("#{API}/v1/tickets?state=open", headers=auth) {
    Ok(found) => {
      if found.status != 200 { fail("acme answered #{int.to_str(found.status)}: #{found.body}") }
      page := json.decode[Ticket_Page](found.body) |> ok ?? fail("acme sent no tickets")
      tickets = page.items
    }
    Err(err) => fail("acme: #{err.message}")
  }
  for ticket in tickets { io.print("· #{ticket.title}") }
  note := "{\"body\": \"#{int.to_str(len(tickets))} öppna ärenden — 日本 ✓\"}"
  match net.http_post("#{API}/v1/tickets/1/comments", note, headers=auth) {
    Ok(posted) => {
      if posted.status >= 400 { fail("acme refused the comment: #{int.to_str(posted.status)}") }
    }
    Err(perr) => fail("acme: #{perr.message}")
  }
  comment := "#{API}/v1/comments/7"
  match net.http_request("delete", comment, headers=auth, timeout=10s) {
    Ok(_) => io.print("deleted #{comment}")
    Err(gone) => io.print("not deleted: #{gone.message}")
  }
}
```

**Errors**

- `missing argument url of net.http_get`, for `net.http_get()`, and `missing argument body of net.http_post`, for `net.http_post(url)`.
- `expected map[str, str], found list[str]`, with the note `parameter headers of net.http_get takes a map[str, str]`, for headers of another type.
- `expected duration, found int`, with the note `parameter timeout of net.http_get takes a duration`, for `timeout=30`. Hint: `a duration has a unit: write 30s or 30m`.
- `body is named-only`, for a body passed to `net.http_request` by position, such as `net.http_request("PUT", url, "{}")`. Hint: `pass it by name: body="{}"`. `headers` and `timeout` are named-only too.
- `expected net.Http_Response, found result[net.Http_Response, net.Http_Error]`, for `net.http_get(…)` where a response is expected, and `net.http_post(…) gives one result[net.Http_Response, net.Http_Error], not 2 values` for a destructuring (§4.3). Hint: `match it: match net.http_post(…) { Ok(resp) => …; Err(err) => … }`, with the call and the names as written. `net.http_request` reads the same.
- `result[net.Http_Response, net.Http_Error] values cannot be compared`, for `net.http_get(…) == nil` (§2.13).
- `net.Http_Response has no field "<field>"`. Hint: `its fields are status, headers and body`.
- `net.Http_Error has no field "<field>"`. Hint: `its fields are message`.
- `std namespace net has no member "<name>"`. Hint: the member it is close to, `did you mean "http_get"?` for `net.http_gett`, or else `its members are http_get, http_post and http_request`.
- `net.http_get is a function`, for `net.http_get` read without a call. Hint: `call it: net.http_get(…)`.
- `unknown name "http_post"`, for a bare `http_post(…)`. Hint: `http_post is in std:net: net.http_post`, with the file's `as` name for `std:net`, and the same for `http_get` and `http_request`.
- `net is not imported in this file` (§12.5).
- The call's error, a `net.Http_Error` whose `message` says why no answer came: `not sent: jail "offline" does not list api.example.com:443`; `no answer within 30s`, with the call's timeout; `more than 10 redirects`; `redirect failed`; `the response body is over the 16 MiB limit`; `connection refused`; `host not found`; `invalid url "<url>": <why>`; `invalid header name "<name>"`; `invalid value for header "<name>"`; `invalid method "<method>"`; and the client's own words for any other failure, such as a TLS one.
- Fails the run: `net.http_get's timeout cannot be negative`, and the same for `net.http_post` and `net.http_request`.

### 14.18 `path`

| Signature | Does | At load |
| --- | --- | --- |
| `path.join(parts: list[str]) -> str` | `parts` joined by one separator each, empty parts dropped and no separator doubled where two parts meet | yes |
| `path.base(p: str) -> str` | the last name in `p`, trailing separators ignored | yes |
| `path.dir(p: str) -> str` | `p` without its last name; `"."` when it has no directory | yes |
| `path.ext(p: str) -> str` | the last name's extension from its last `.`, or `""` | yes |
| `path.abs(p: str) -> str` | `p` joined onto the current directory, or `p` when it is absolute | no |
| `path.home() -> str?` | the home directory of the environment the code runs in, the daemon's or a jail's; `nil` when it is unset or empty | no |

- **They read text only**, `path.home` aside. None touches the filesystem, resolves a symlink, or resolves `.` or `..`, and a path need not exist. A separator is `/`, and `\` too on Windows. Names are UTF-8 and keep every character: `path.base("logs/rapport — 日本.md")` is `"rapport — 日本.md"`.
- **`path.join` takes its parts as one list**, since a proc takes no variadic arguments (§6.2): `path.join([ dir, "logs", name ])`, not `"#{dir}/#{name}"`. It drops empty parts and writes the platform's separator, `/` or `\`, between the parts it keeps. Where two parts meet, the separators that end the first and start the second become one, so `path.join([ "/srv/", "/site" ])` is `"/srv/site"` and `path.join([ "a", "/", "b" ])` is `"a/b"`. The first part's leading separators, the last part's trailing ones and a doubled separator inside one part stay as written: `path.join([ "a", "b/" ])` is `"a/b/"`. `path.join([])` is `""`.
- **`path.base` and `path.dir` split a path at its last name**, trailing separators ignored: `path.base("/a/b/")` is `"b"` and `path.dir("/a/b/")` is `"/a"`. A path with no separator has the `dir` `"."`, as `path.dir("b")` does. A root is its own `dir` and `base`: `path.dir("/")` and `path.base("/")` are `"/"`. `path.base("")` is `""`.
- **`path.ext` is the base name's text from its last `.`**, unless that `.` starts the name: `path.ext("a.tar.gz")` is `".gz"`, and `path.ext("a")`, `path.ext(".bashrc")` and `path.ext("..")` are `""`.
- **`path.abs` joins `p` onto the current directory** (§17.3), as `path.join` does: the service's `work_dir`, the worktree inside `with git.worktree(…)`, or afkd's own working directory when the service sets none, made absolute as a command's is. So `path.abs("x")` is the `$(pwd)/x` a `$` line in the same place prints. An absolute `p` comes back as written, and a `..` in it is kept.
- **`path.home` reads `HOME`**, or `USERPROFILE` on Windows, from the environment of the process the code runs in, as `env.get` reads it (§14.5): the daemon's, and in a jailed block the jail's, so there it is `nil` unless the jail's `env` lists `HOME`. It is `nil` when the variable is unset or empty, and when its value is not UTF-8, as `os.which` gives `nil` for absence (§14.12).
- **None of the six can fail**, so none returns an error and there is no `path.Error`. They open no node in the run tree.
- **No local, parameter or declaration is named `path`** in a file that imports `std:path` (§4.3, §12.6): it is `` `path` is already the package std:path ``, and so is a local definition (§5.4). To keep the name for a local, import the package `as` another name, `import "std:path" as paths`, and call `paths.join(…)`.

```afk
import "std:path"

main :: proc() {
  report := path.join([path.home() ?? "/tmp", "reports", "rapport — 日本.md"])
  if path.ext(report) != ".md" { fail("#{path.base(report)} is not markdown") }
  $ mkdir -p #{path.dir(report)}
  $ pandoc -o #{report} #{path.abs("notes/今日.md")}
}
```

**Errors**

- `missing argument parts of path.join`, for `path.join()`, and `missing argument p of path.abs`, for `path.abs()`; `path.base`, `path.dir` and `path.ext` read the same.
- `expected list[str], found str`, with the note `parameter parts of path.join takes a list[str]`, for one string given to `path.join`, such as `path.join("logs — 日本")`. Hint: `write [ "logs — 日本" ]` for that literal.
- `expected str, found int`, with the note `parameter p of path.base takes a str`, for a path of another type, such as `path.base(42)`. Hint: `write "42"` for that literal.
- `path.home takes 0 positional arguments`, for an argument to `path.home`. Hint: `remove the extra argument`.
- `expected str, found str?`, for `s: str = path.home()`. Hint: `path.home() may be nil: give a fallback with path.home() ?? …, or copy it into a local and check that: x := path.home(), then if x != nil { … }`.
- `std namespace path has no member "<name>"`. Hint: the member it is close to, `did you mean "home"?` for `path.hom`, or else `its members are join, base, dir, ext, abs and home`.
- `path.home is a function`, for `path.home` read without a call. Hint: `call it: path.home(…)`.
- `unknown name "home"`, for a bare `home()`. Hint: `home is in std:path: path.home`, with the file's `as` name for `std:path`. A bare `base`, `dir` or `ext` reads the same, its hint naming it. A bare `join(…)` hints `join is in std:path: path.join` in a file that imports `std:path` and not `std:str`, `join is in std:str: str.join` in one that imports only `std:str`, and `join is in std:path and std:str: path.join or str.join` in one that imports neither. A bare `abs(…)` hints `abs is in std:path: path.abs` in a file that imports `std:path` and not `std:math`, `abs is in std:math: math.abs` in one that imports only `std:math`, and `abs is in std:math and std:path: math.abs or path.abs` in one that imports neither.
- `path is not imported in this file` (§12.5).

### 14.19 `str`

| Signature | Does | At load |
| --- | --- | --- |
| `str.split(s: str, sep: str) -> list[str]` | `s` cut at every `sep`, which is dropped; its characters when `sep` is `""` | yes |
| `str.join(xs: list[str], sep: str) -> str` | the strings of `xs` with `sep` between each two | yes |
| `str.lines(s: str) -> list[str]` | the lines of `s`, each without its `\n` or `\r\n`; no empty last line after a final line end | yes |
| `str.trim(s: str) -> str` | `s` without the whitespace at either end | yes |
| `str.trim_start(s: str) -> str` | `s` without the whitespace at its start | yes |
| `str.trim_end(s: str) -> str` | `s` without the whitespace at its end | yes |
| `str.replace(s: str, old: str, new: str) -> str` | `s` with every `old` replaced by `new`, left to right | yes |
| `str.contains(s: str, sub: str) -> bool` | whether `sub` occurs in `s` | yes |
| `str.starts_with(s: str, prefix: str) -> bool` | whether `s` begins with `prefix` | yes |
| `str.ends_with(s: str, suffix: str) -> bool` | whether `s` ends with `suffix` | yes |
| `str.lower(s: str) -> str` | `s` in lower case, by Unicode's case mapping | yes |
| `str.upper(s: str) -> str` | `s` in upper case, by Unicode's case mapping | yes |
| `str.slice(s: str, from: int, ~to: int? = nil) -> str` | the characters of `s` from `from` up to `to`, clamped to its length | yes |
| `str.sha256(text: str) -> str` | the SHA-256 of `text`'s UTF-8 bytes, as 64 lowercase hex digits | yes |
| `str.from_enum(x) -> str` | the name of `x`'s member as declared, without the values it carries | yes |

- **They keep every character.** A string is UTF-8, and a character is a Unicode scalar value, the unit `len` counts (§2.2). Matching is exact, with no case folding and no normalization: `str.contains("ABC", "b")` is `false`, and a precomposed `é` does not match `e` followed by U+0301.
- **`str.split` cuts at every `sep`**, left to right and without overlap, and gives one more item than `sep` occurs: `str.split("a,b,,c", ",")` is `[ "a", "b", "", "c" ]`, and `str.split("", ",")` is `[ "" ]`. So `str.join(str.split(s, sep), sep)` is `s` again. An empty `sep` gives the characters: `str.split("日本ü", "")` is `[ "日", "本", "ü" ]`, and `str.split("", "")` is `[ ]`. A run of spaces is not one separator, so `str.split("a  b", " ")` is `[ "a", "", "b" ]`.
- **`str.join` puts `sep` between each two items** and nothing at either end: `str.join([ ], ",")` is `""`, and `str.join([ "a" ], ",")` is `"a"`.
- **`str.lines` ends a line at `\n` or `\r\n`** and drops it, so a command's output with Windows line ends splits as cleanly as one without. A lone `\r` is not a line end and stays in its line. A line end that ends `s` gives no empty last line: `"a\r\nb\n\nc\n"` gives `[ "a", "b", "", "c" ]`, `""` gives `[ ]` and `"\n"` gives `[ "" ]`.
- **`str.trim` drops Unicode whitespace from both ends**, `str.trim_start` from the start only and `str.trim_end` from the end only: spaces, tabs, `\r`, `\n`, a no-break space and an ideographic space U+3000 go. A zero-width space U+200B is not whitespace and stays. `str.trim_start("  a b \n")` is `"a b \n"`, and `str.trim_end("  a b \n")` is `"  a b"`.
- **`str.replace` replaces every `old`**, left to right and without overlap: `str.replace("aaa", "aa", "b")` is `"ba"`. An empty `old` puts `new` before every character and at the end: `str.replace("abc", "", "-")` is `"-a-b-c-"`.
- **`str.contains`, `str.starts_with` and `str.ends_with` find an empty `sub`, `prefix` or `suffix`** in every string, `""` included.
- **`str.lower` and `str.upper` use Unicode's default case mapping**, with no locale's: `str.upper("straße")` is `"STRASSE"`, longer than what it was given, `str.lower("ΟΔΟΣ")` is `"οδος"` with a final sigma, and `str.lower("İ")` is `"i̇"`, an `i` and a combining dot.
- **`str.slice` takes the characters of `s`** as `len` counts them, not its bytes, from index `from` up to but not including `to`, the way `..<` counts (§4.6). A `to` left out, or `nil`, is the end. Each index is clamped to the length: an index past the end takes what is there, a negative one counts as `0`, and a `to` at or below `from` gives `""`. Nothing counts from the end. `str.slice("naïve — 素朴", 0, to=5)` is `"naïve"`, and `str.slice("naïve — 素朴", 8)` is `"素朴"`. `list.slice` is the same cut of a list (§14.24).
- **`str.sha256`** gives the checksum of the string's UTF-8 bytes (§14.13).
- **`str.from_enum`** gives the name of the member `x` is, as the enum declares it: `str.from_enum(Target.Staging)` is `"Staging"`. No enum interpolates (§1.8), so this is how a member's name becomes text, as in `#{str.from_enum(t)}`. Its `x` is a value of any enum, one the file declares, afkd's (`afkd.Priority`), a std package's (`time.Weekday`) or a plugin's own (§13.3), and it has no one type, so the table writes it untyped, as `len(x)` is (§14.2). Written where no enum is expected, the member is written in full, `str.from_enum(Target.Staging)`, since a bare `Staging` is an unknown name there (§2.4). A member that carries values, `Failed("red", 101)`, gives its name alone, `"Failed"`, with the values left out. Any value of another type is an error.
- **None of the fifteen can fail**, so none returns an error and there is no `str.Error`. They open no node in the run tree.
- **No local, parameter or declaration is named `str`** in a file that imports `std:str` (§4.3, §12.6): it is `` `str` is already the package std:str ``, and so is a local definition (§5.4); `str` where a type is written stays the type. To keep the name for a local, import the package `as` another name, `import "std:str" as text`, and call `text.trim(…)`.

```afk
import "std:str"

main :: proc() {
  branches := sh("git branch --list --no-color") |> ok ?? fail("cannot list the branches")
  for line in branches.stdout |> str.lines {
    branch := line |> str.replace("*", "") |> str.trim
    stale := branch |> str.lower |> str.contains("wip") || branch |> str.ends_with("-old")
    if branch |> str.starts_with("afk-") && !stale {
      $ echo #{str.upper(branch)}: #{str.join(str.split(branch, "-"), " ")} — 日本 ✓ #{str.slice(branch, 0, to=8)}
    }
  }
}
```

An enum member becomes the text of its name, with or without the values it carries:

```afk
import "std:str"

Target :: enum { Staging, Production }

Build :: enum {
  Queued,
  Failed(str, int),
}

describe :: proc(t: Target, b: Build) -> str {
  "#{str.from_enum(t)} is #{str.from_enum(b)} — 日本 ✓"
}
```

**Errors**

- `str.from_enum takes an enum value, not an int`, for `str.from_enum(3)`, and the same for any other type, `not a str`, `not a duration`, `not a time.Time`, `not a Repo` for a struct, `not a list[str]`. Hint: `int.to_str writes an int as text`, and the same with `float`, `bool`, `duration` and `time` for those types, under the file's `as` name for each package; for a `T?`, `<name> may be nil: check it first with if <name> != nil { … }, or give a fallback: <name> ?? …`; for any other type, `it writes the name of an enum value's member`.
- `missing argument sep of str.split`, for `str.split("a")`; `missing argument new of str.replace`, for `str.replace("a", "b")`; `missing argument sub of str.contains`, `missing argument prefix of str.starts_with` and `missing argument suffix of str.ends_with` for one argument to those; and `missing argument s of str.trim`, for `str.trim()`, with `str.trim_start`, `str.trim_end`, `str.lines`, `str.lower` and `str.upper` reading the same. `str.join()` gives `missing arguments xs and sep of str.join`, and `str.slice("abc")` gives `missing argument from of str.slice`.
- `expected str, found list[str]`, with the note `parameter s of str.slice takes a str`, for `str.slice(names, 0)`; and `to is named-only` for `str.slice("abc", 0, 2)`, with the hint `pass it by name: to=2` (§3.7).
- `expected list[str], found str`, with the note `parameter xs of str.join takes a list[str]`, for one string given to `str.join`, such as `str.join("a, 日本", ", ")`. Hint: `write [ "a, 日本" ]` for that literal.
- `expected str, found int`, for an item of another type in the list given to `str.join`, such as the `7` of `str.join([ "日本", 7 ], ",")`. Hint: `write "7"` for that literal.
- `expected str, found int`, with the note `parameter s of str.split takes a str`, for text of another type, such as `str.split(42, ",")`. Hint: `write "42"` for that literal.
- `str.trim takes 1 positional argument`, for a second argument to `str.trim`, and `str.trim_start takes 1 positional argument` and `str.trim_end takes 1 positional argument` for one to those. Hint: `remove the extra argument`.
- `expected int, found list[str]`, for `n: int = str.lines(s)`, with the note `local n is declared here (<file>:<line>)`.
- `std namespace str has no member "<name>"`. Hint: the member it is close to, `did you mean "upper"?` for `str.uper`, or else `its members are split, join, lines, trim, trim_start, trim_end, replace, contains, starts_with, ends_with, lower, upper, slice, sha256 and from_enum`.
- `str.trim is a function`, for `str.trim` read without a call. Hint: `call it: str.trim(…)`.
- `unknown name "split"`, for a bare `split(…)`. Hint: `split is in std:str: str.split`, with the file's `as` name for `std:str`. A bare `lines`, `trim`, `trim_start`, `trim_end`, `starts_with`, `ends_with`, `lower` or `upper` reads the same, its hint naming it. A bare `join(…)` hints `join is in std:str: str.join` in a file that imports `std:str` and not `std:path`, `join is in std:path: path.join` in one that imports only `std:path`, and `join is in std:path and std:str: path.join or str.join` in one that imports neither; a bare `replace(…)` does the same with `std:re`, `replace is in std:re and std:str: re.replace or str.replace`. A bare `sha256(…)` hints `sha256 is in std:str: str.sha256` (§14.13).
- `unknown name "contains"`, for a bare `contains` or `slice` call, which `str` and `list` both hold. Hint: `contains is in std:str and std:list: str.contains or list.contains`, each call under the file's `as` name, and only the package the file imports where it imports one of them (§14.24).
- `expected a list, found str`, for `list.contains("abc", "b")` or `list.slice("abc", 0)`: they test and cut a list's items, which `str.contains` and `str.slice` do a string's. Hint: `did you mean "str.contains()"?` or `"str.slice()"?`, with the file's `as` name for `std:str`, and in a file that does not import `std:str`, `did you mean "str.contains()"? add import "std:str" at the top of the file` (§14.24).
- `unknown name "str"`, for `str.trim(…)` in a file that imports `std:str` under another name. Hint: `this file imports "std:str" as text: write text.trim`.
- `str is not imported in this file` (§12.5).

### 14.20 `rnd`

| Signature | Does | At load |
| --- | --- | --- |
| `rnd.int(from: int, to: int) -> int` | a whole number from `from` up to but not including `to`; a `to` at or below `from` fails the run | no |
| `rnd.float() -> float` | a number from `0.0` up to but not including `1.0` | no |
| `rnd.uuid_v4() -> str` | a random version 4 UUID, lowercase and hyphenated | no |

- **They draw from the operating system's secure random source**, `getrandom(2)` on Linux, `getentropy` on macOS and `ProcessPrng` on Windows. There is no seed, so no two runs draw alike, and a value is fit for an id or a token nobody may guess.
- **`rnd.int` counts as `list.slice` does**: from `from` up to but not including `to`, so `rnd.int(1, 7)` is a die's face and `rnd.int(7, 8)` is always `7`. Every number in the range is as likely as every other, and the range may span the whole `int` range. A `to` at or below `from` holds no number and fails the run, `rnd.int: to 5 is not above from 5` (§4.13).
- **`rnd.float` is a multiple of 2^-53**, the precision of a `float`, from `0.0` up to but not including `1.0`, each as likely, so `rnd.float() < 0.25` holds a quarter of the time and `1.0` never comes.
- **`rnd.uuid_v4` is RFC 9562's version 4**: 122 random bits, its version digit `4` and its variant digit one of `8`, `9`, `a` or `b`, written as 36 lowercase characters in groups of 8, 4, 4, 4 and 12 hex digits, such as `9b2c4f1e-3a7d-4c58-8e21-6f0d4b7a1c93`.
- **None runs at load** (§5.2): a random value is only known at run time, so a constant, a setting or a parameter's default that calls one is an error, and so is a proc it calls that reaches one.
- **None returns an error**, and there is no `rnd.Error`: a source that cannot be read fails the run, `rnd.float: the random source failed: <why>`. They open no node in the run tree.
- **No local, parameter or declaration is named `rnd`** in a file that imports `std:rnd` (§4.3, §12.6): it is `` `rnd` is already the package std:rnd ``, and so is a local definition (§5.4). To keep the name for a local, import the package `as` another name, `import "std:rnd" as chance`, and call `chance.int(…)`.

```afk
import "std:int"
import "std:rnd"

main :: proc() {
  id := rnd.uuid_v4()
  wait := rnd.int(5, 30)
  if rnd.float() < 0.1 {
    $ echo sampled #{id} — 日本 ✓
  }
  $ echo #{id}: retry in #{int.to_str(wait)}s
}
```

**Errors**

- `missing argument to of rnd.int`, for `rnd.int(1)`; `missing arguments from and to of rnd.int`, for `rnd.int()`.
- `expected int, found str`, for a bound of another type, such as the `"日本"` of `rnd.int("日本", 2)`.
- `rnd.float takes 0 positional arguments`, for an argument to `rnd.float` or `rnd.uuid_v4`. Hint: `remove the extra argument`.
- `std namespace rnd has no member "<name>"`. Hint: the member it is close to, `did you mean "uuid_v4"?` for `rnd.uuidv4`, or else `its members are int, float and uuid_v4`.
- `rnd.float is a function`, for `rnd.float` read without a call. Hint: `call it: rnd.float(…)`.
- `rnd.int() cannot run at load: its value is only known at run time`, for a call in a constant, a setting or a parameter's default. Hint: `a call at load runs the std functions that compute from their arguments, and env.get, os.platform and os.hostname; call rnd.int in a slot`. A proc called at load that calls one is `roll() cannot run at load: it reaches rnd.int at <file>:<line>`.
- `unknown name "uuid_v4"`, for a bare `uuid_v4()`. Hint: `uuid_v4 is in std:rnd: rnd.uuid_v4`, with the file's `as` name for `std:rnd`.
- `rnd is not imported in this file` (§12.5).
- Fails the run: `rnd.int: to <to> is not above from <from>`, for a `to` at or below `from`; and `rnd.int: the random source failed: <why>`, and the same for `rnd.float` and `rnd.uuid_v4`, for a source that cannot be read.

### 14.21 `fn`

| Signature | Does | At load |
| --- | --- | --- |
| `fn.compose(f: proc(x: A) -> B, g: proc(y: B) -> C) -> proc(x: A) -> C` | a proc value that runs `f`, then `g` on its result | yes |
| `fn.partial(p, param=value, …) -> proc(…)` | a proc value of `p` with each parameter written after it set to a copy of its value (§6.6) | yes |

- **`compose` takes its procs as proc values** (§6.4): a proc by its name, an imported one (`deploy.ship`), a local proc, an `fn.partial(…)` (§6.6), a std value such as `int.to_str` (§14.9), another `fn.compose(…)`, or a value of a proc type held in a local, a parameter or a field. Each fits the shape its parameter writes as any proc fits a proc type (§2.7): `A` and `B` are the types of `f`'s one parameter and the one value it returns, and `C` is the type of the one value `g` returns, which takes what `f` returns. A proc written inline is a proc value too (§6.4), and may leave out the types the shape gives it: `g`'s parameter is `B`, and `C` is what its last expression gives; `f` writes its own parameter's type.
- **`partial` follows §6.6.** It sets some of a proc's parameters and gives a proc value of the rest, calling nothing: its proc is named directly, not passed as any proc value, and every other argument sets one of its parameters by name.
- **`compose` calls nothing.** Its value carries `f` and `g` and nothing else, so it is no closure (§6.4). A call through it, `h(x)`, runs `f(x)`, then `g` on what `f` returned, each its own node. In the call graph, a call through a value of its type reaches what a call through `f` and through `g` reach (§6.3).
- **At load** (§5.2), both run as in a run, and neither calls its proc, so a constant may hold `fn.compose(build, ship)` whatever `build` does. A proc they take is written in the call: by its name, as an `fn.partial` of one or as an `fn.compose` of those. The `list` functions that call a proc (§14.24) run at load too, and are `std:list`'s.
- **No local, parameter or declaration is named `fn`** in a file that imports `std:fn` (§4.3, §12.6): it is `` `fn` is already the package std:fn ``, and so is a local definition (§5.4). To keep the name for a local, import the package `as` another name, `import "std:fn" as each`, which reads `each.compose(…)` and `each.partial(…)`. `fn` before a name at the top level is still the error that says a proc is declared with `::` (§1.6).

**Errors**

- `expected proc(x: A) -> B, found proc(a: int, b: int) -> int`, for a `compose` whose `f` is not one parameter to one value, with the note `parameter f of fn.compose takes a proc(x: A) -> B, where A and B are the types of its one parameter and the one value it returns`. Hint: `pass a proc of one parameter that returns one value`. A `g` that does not take what `f` returns is `expected proc(y: int) -> int, found proc(s: str) -> int`, with the note `parameter g of fn.compose takes a proc(y: int) -> int`.
- `cannot tell the type of n`, for a `compose` `f` written inline that leaves its parameter's type out, which no shape gives (§6.4).
- `std namespace fn has no member "map"`, for any of `map`, `filter`, `any`, `all`, `find` and `sort_by` read from `fn`, which are `std:list`'s (§14.24); for a member it is close to, as `fn.compos`, the hint is `did you mean "compose"?`. `fn.compose is a function`, for `fn.compose` read without a call. Hint: `call it: fn.compose(…)`.
- `fn is not imported in this file` (§12.5).

### 14.22 Trigger packages

Each compiled-in service kind is a package of its own, which binds the kind's name. Chapter 11 has each kind's settings and slots.

| Package | Kind | Types | Section |
| --- | --- | --- | --- |
| `svc:interval` | `interval` | none | §11.2 |
| `svc:daily` | `daily` | none | §11.3 |
| `svc:hourly` | `hourly` | none | §11.4 |
| `svc:monthly` | `monthly` | none | §11.5 |
| `svc:manual` | `manual` | none | §11.8 |
| `svc:fswatch` | `fswatch` | none | §11.6 |
| `svc:webhook` | `webhook` | `webhook.Request` | §11.7 |

- A kind is written under the name the file binds its package as: `service(periodic)` beside `import "svc:interval" as periodic`.
- These packages hold no functions and no values, so reading a member of one as a value is an error that says what it declares.

**Errors**

- `std package webhook has no value "<name>"`. Hint: `webhook declares only service kind webhook and type webhook.Request`.
- `webhook.Request is a type, not a value`. Hint: `write it where a type goes, as in p: webhook.Request`.
- `service kind hourly is not imported in this file` (§11.1).

### 14.23 Agent packages

`ai:claude` and `ai:codex` are afkd's compiled-in agent kinds, a package each of the `ai` collection.

| Package | Kind | Types | Function | At load |
| --- | --- | --- | --- | --- |
| `ai:claude` | `claude` | `claude.Agent`, `claude.Session`, `claude.Error`, `claude.Effort` | `claude.session(agent: claude.Agent, ~key: str? = nil) -> claude.Session` | no |
| `ai:codex` | `codex` | `codex.Agent`, `codex.Session`, `codex.Error`, `codex.Effort` | `codex.session(agent: codex.Agent, ~key: str? = nil) -> codex.Session` | no |

- An agent of the kind is made by the call `claude.agent(…)`, under the name the file binds the package as (§7.1). Its arguments are §7.2's settings, and a call to it returns §7.4's result. An agent and a session read their spend as fields, `cost`, `turns` and `duration` on claude and `turns` and `duration` on codex (§7.4).
- `claude.Effort` is the enum of the kind's `effort` words, `claude.Effort.High` (§2.8).
- `session` makes or resumes a conversation with an agent of the package's kind (§7.5), which replies as the agent does. With no key, or a `nil` one, it makes a conversation that lasts the run, and an empty key fails the run.
- `import "vendor:claude"` and `import "vendor:codex"` are the unknown collection `vendor`, an error at the import whose hint writes the `ai` one (§12.5).

**Errors**

- `agent kind claude is not imported in this file` (§7.1).
- `unknown collection "vendor"`, for `import "vendor:claude"`. Hint: `write import "ai:claude"` (§12.5).
- `expected claude.Agent, found codex.Agent`, with the note `parameter agent of claude.session takes a claude.Agent` (§7.5).
- `std package claude has no value "session_open"`. Hint: `write claude.session(coder, key="notes")` (§7.5).
- `std package claude has no value "<name>"`, with a hint naming what it declares, or `did you mean "claude.session"?`.
- Fails the run: `claude.session: the key is empty`.

### 14.24 `list`

| Signature | Does | At load |
| --- | --- | --- |
| `list.push(mut xs: list[T], x: T)` | adds `x` at the end of the caller's `xs`, as a `mut` argument changes it (§3.7) | no |
| `list.concat(a: list[T], b: list[T]) -> list[T]` | a new list of the items of `a`, then those of `b`; both are left as they were | yes |
| `list.contains(xs, x) -> bool` | whether an item of list `xs` equals `x` (§3.3) | yes |
| `list.sort(xs) -> list[T]` | the strings of `xs` in byte-wise order, or its numbers from least to greatest (§3.3) | yes |
| `list.reverse(xs) -> list[T]` | the items of `xs`, last first | yes |
| `list.unique(xs) -> list[T]` | the items of `xs` without repeats, the first of each kept in order (§3.3) | yes |
| `list.slice(xs, from: int, ~to: int? = nil) -> list[T]` | the items of `xs` from `from` up to `to`, clamped to its length | yes |
| `list.map(xs: list[T], f: proc(x: T) -> U) -> list[U]` | each item of `xs` through `f`, in order | yes |
| `list.filter(xs: list[T], keep: proc(x: T) -> bool) -> list[T]` | the items of `xs` that `keep` returns `true` for, in order | yes |
| `list.any(xs: list[T], test: proc(x: T) -> bool) -> bool` | whether some item of `xs` passes `test`; `false` for an empty list | yes |
| `list.all(xs: list[T], test: proc(x: T) -> bool) -> bool` | whether every item of `xs` passes `test`; `true` for an empty list | yes |
| `list.find(xs: list[T], test: proc(x: T) -> bool) -> T?` | the first item of `xs` that passes `test`, or `nil` | yes |
| `list.sort_by(xs: list[T], key: proc(x: T) -> K) -> list[T]` | the items of `xs` in the order `list.sort` gives their keys, equal keys keeping their order | yes |

- **`push` changes the caller's variable** as any `mut` argument does (§3.7): `xs` is written `mut`, and is a local, or a field or an item of one, of any list type, whose item type is the `T` of the call. With `map.delete` (§14.25) it is one of the two std parameters that take `mut`. It is a statement, as `map.delete` is, and gives no value.
- **`x` is typed by the list.** `x` is typed as an assignment to the list's item type is (§2.12), so a `Member` takes the list's enum, and an item of another type is an error naming both types. A `str?` does not enter a `list[str]`. An empty `[ ]` given as `xs` takes its item type from `x`.
- **`concat` types `b` as `a`**, so a `Member` in `b` takes the enum of `a`'s items and a list of another type is an error naming both. An empty `[ ]` on either side takes the type of the other.
- **`concat` leaves both lists as they were** and gives a new one, `a`'s items and then `b`'s, in order. It never fails and opens no node. It runs at load (§5.2), so a constant may call it, `TRUST :: list.concat(BASE_TRUST, [ "/etc/resolv.conf" ])`; `push` does not, since it changes a variable, so a proc a constant calls that pushes is refused as one that calls `map.delete` is.
- **`contains`, `sort`, `reverse`, `unique` and `slice`** each give a new value and leave their list as it was. None of them can fail, so each returns its one value, opens no node and runs at load:
  - **`contains`** tells whether an item of `xs` is `==` `x` (§3.3), `-0.0` equal to `0.0`. `x` is typed as an item of the list, so a `Member` takes the list's enum, `list.contains(targets, Staging)`, where `targets` is a `list[Target]`, and an item of another type is `cannot compare`. An empty `[ ]` as `xs` takes its item type from `x`. Items must compare, so a list of procs is an error.
  - **`sort`** orders a `list[str]` byte-wise, the order a map's keys iterate in (§4.6), so `"Zebra"` comes before `"apple"` and `"Émile"` after both. It orders a `list[int]` or a `list[float]` from least to greatest. It is stable, so `-0.0` and `0.0`, which are equal, keep their order. A list of anything else, enums and bools included, is an error.
  - **`reverse`** gives the items of a list, last first.
  - **`unique`** drops each item that is `==` an earlier one (§3.3), so the first of each stays, in order: `list.unique([ 0.0, -0.0 ])` is `[ 0.0 ]`. Its items must compare, so a list of procs or agents is an error.
  - **`slice`** takes the items from index `from` up to but not including `to`, the way `..<` counts (§4.6). A `to` left out, or `nil`, is the end. Each index is clamped to the length: an index past the end takes what is there, a negative one counts as `0`, and a `to` at or below `from` gives `[ ]`. Nothing counts from the end. The characters of a string are `str.slice`'s (§14.19).
  - A result has the type of the argument: `list.sort(xs)` over a `list[int]` is a `list[int]`, and `list.slice(names, 0, to=3)` over a `list[str]` is a `list[str]`.
- **`push` fails only where its place is not there**: `list.push(mut m[k], x)` on a key `m` lacks, or `list.push(mut xs[i], x)` on a list index past the end, fails the run (§4.4, §4.13), where a read of either is `nil` (§3.6), and no key is added. It opens no node. It is a step of the run as an assignment is.
- **`list` stays the type's name** in a file that imports `std:list`: `list[str]` is the type where a type is written and `list.push` the package's function, as `str` is both (§14.19) and `map` is beside `std:map` (§14.25). A local named `list` is refused where the file imports the package, as `str` is.
- **`+` and `+=` join no lists** (§3.2, §4.4): `list.push` and `list.concat` are the one way to grow and join a list, and `xs + ys` and `xs += [ x ]` are load errors whose hints write them.
- **`map`, `filter`, `any`, `all`, `find` and `sort_by` take their proc as a proc value** (§6.4): a proc by its name, an imported one (`deploy.ship`), a local proc, an `fn.partial(…)` (§6.6), a std value such as `int.to_str` (§14.9), an `fn.compose(…)` (§14.21), or a value of a proc type held in a local, a parameter or a field. Each calls the proc with positional arguments, in the caller's context (§6.5), as a call through a value: each call is a node of the run's tree labelled with the name of the proc it holds and the item it was given, `shout("web")`.
- **`T` is read off the list, so a `Member` takes the list's enum.** In `list.find([ Stage.Review, Draft ], open)`, the bare `Draft` is `Stage.Draft` (§2.4), and the call is a `Stage?`. An empty `[ ]` has no `T`, and is an error.
- **What fits.** The proc fits the shape its parameter writes as any proc fits a proc type (§2.7). `T` is the item type of `xs`, and `U` and `K` are the type of the one value the proc returns. So `keep` is a `proc(x: T) -> bool` exactly: a proc of another parameter type, of a second parameter, defaulted or not, of a `~` parameter, or that returns another type does not fit, and neither does one that returns nothing, several values or `!` where a letter after the arrow is wanted. A `sort_by` key is a `str`, an `int` or a `float`, which `list.sort` orders.
- **A proc written inline is a proc value too** (§6.4): `list.filter(names, proc(n) { len(n) > 3 })`. It may leave out the types the shape gives it: `n` is `T`, and `-> bool` is what `filter`'s `keep` returns. Where the shape leaves the return open, `map`'s `U` and `sort_by`'s `K`, the proc's last expression gives it. It copies the locals it reads when it is made, as the call runs, so `proc(c) { c.age > min }` holds the `min` it was made with.
- **`map`, `filter` and `sort_by` give new lists** and leave `xs` as it was. `sort_by` calls `key` once for each item, then orders the items by their keys as `list.sort` orders a list: strings byte-wise and numbers from least to greatest. It is stable, so items with equal keys keep their order.
- **`any`, `all` and `find` stop at the first item that settles them**: `any` and `find` at the first item that passes, `all` at the first that does not, and the proc is never called on the items after it. `any` of an empty list is `false`, `all` of one is `true` and `find` of one is `nil`.
- **The proc's failure is the caller's.** A `fail` in the proc, or a fault, fails the run as at a direct call (§4.13), with the proc's own reason.
- **At load** (§5.2), each of the six runs as in a run. Each call through the proc pays the load's steps as any call does, and a `fail` in it fails the load. A proc a `list` function calls at load is written in the call: by its name, as an `fn.partial` of one or as an `fn.compose` of those, and it only computes. A proc value held in a constant, a local or a parameter is a call through a value, which a call at load refuses, and a std value such as `int.to_str` is not known at load (§6.4). So is a proc written inline, which is made when code runs.

```afk
import "std:bool"
import "std:int"
import "std:io"
import "std:list"

Card :: struct { title: str, labels: list[str] }

label :: proc(mut card: Card, text: str) {
  list.push(mut card.labels, text)
}

main :: proc() {
  mut problems: list[str] = []
  list.push(mut problems, "subject ends in a full stop")
  list.push(mut problems, "本文 ✓")
  base := ["docs", "bug"]
  everything := base |> list.concat(problems)
  mut card := Card{ title: "crash on start — 起動", labels: base }
  label(mut card, "urgent")
  for p in everything |> list.unique |> list.sort |> list.slice(0, to=3) {
    io.println(p)
  }
  io.println(
    "#{int.to_str(len(card.labels))} labels on #{card.title} #{bool.to_str(list.contains(card.labels, "bug"))}",
  )
}
```

It prints the first three of `everything` sorted and without repeats, `bug`, `docs` and `subject ends in a full stop`, then `3 labels on crash on start — 起動 true`: `base` is as it was, and `card` holds a copy of it with `urgent` added.

<!-- validate: steps -->
```afk
steps := ["lint", "build", "test", "build", "ship"]
ordered := steps |> list.unique |> list.sort
for step in ordered |> list.reverse |> list.slice(0, to=2) {
  $ echo #{step}
}
$ echo #{int.to_str(len(ordered))} #{bool.to_str(list.contains(ordered, "ship"))}
```

The loop prints `test` and `ship`, and the last line `4 true`: `ordered` is `[ "build", "lint", "ship", "test" ]`.

```afk
import "std:io"
import "std:list"

Card :: struct { title: str, labels: list[str], age: int }

is_bug :: proc(c: Card) -> bool { c.labels |> list.contains("bug") }
age :: proc(c: Card) -> int { c.age }
title :: proc(c: Card) -> str { c.title }

bug_titles_by_age :: proc(cards: list[Card]) -> list[str] {
  cards |> list.filter(is_bug) |> list.sort_by(age) |> list.map(title)
}

main :: proc() {
  cards := [
    Card{ title: "crash on start — 起動", labels: ["bug"], age: 9 },
    Card{ title: "dark mode", labels: ["feature"], age: 3 },
    Card{ title: "typo in the guide", labels: ["bug", "docs"], age: 2 },
  ]
  for t in bug_titles_by_age(cards) {
    io.println(t)
  }
}
```

It prints `typo in the guide`, then `crash on start — 起動`: the two bugs, the younger first.

A proc that needs a local of the code around it is written in the call. Each takes its types from the call, and `older` copies `min`:

<!-- validate: decl -->
```afk
import "std:list"

Card :: struct { title: str, age: int }

older_titles :: proc(cards: list[Card], min: int) -> list[str] {
  older := cards |> list.filter(proc(c) { c.age > min })
  older
    |> list.sort_by(proc(c) { c.age })
    |> list.map(proc(c) { "#{c.title} (#{int.to_str(c.age)})" })
}
```

**Errors**

- `expected str, found int`, for `list.push(mut problems, 3)` onto a `list[str]`, with the note `parameter x of list.push takes a str`; the same for a `str?`.
- `expected list[str], found list[int]`, for `list.concat(names, ints)`, with the note `parameter b of list.concat takes a list[str]`.
- `xs of list.push is mut, so the call changes it`, for `list.push(problems, "x")`. Hint: `write list.push(mut problems, …)` (§3.7).
- `a of list.concat is not mut`, for a `mut` before a `concat` argument. Hint: `drop the mut`.
- A `mut` argument that is no place, or a place that is not a list, is the error `mut` gives anywhere (§3.7).
- `list.push returns nothing, so it is a statement only`, for `n := list.push(mut xs, x)`. Hint: `call it on a line of its own`.
- `` `fixed` is not mut ``, for `list.push(mut fixed, "x")` onto a name not declared `mut`. Hint: `declare it mut fixed := …` (§4.4).
- `cannot infer the item type of an empty list`, for `list.concat([ ], [ ])`, `list.sort([ ])` or `list.reverse([ ])`. Hint: `write it where its type is known, such as an argument or an assignment to a typed local` (§2.3).
- `expected a list, found str`, for `list.reverse("abc")` or `list.unique("abc")`, with no hint, and for `list.contains("abc", "b")` or `list.slice("abc", 0)`, whose hint is `did you mean "str.contains()"?` or `"str.slice()"?`, with the file's `as` name for `std:str`, and in a file that does not import `std:str`, `did you mean "str.contains()"? add import "std:str" at the top of the file` (§14.19). A list of the wrong item type is §3.3's `cannot compare` error, with no such hint.
- `expected a list of strings or numbers, found list[bool]`, for `list.sort([ true ])`.
- `cannot compare int with str`, for `list.contains([ "a" ], 3)`. Hint: `the second argument of list.contains is one item of the list`.
- `proc() values cannot be compared`, for `list.unique` or `list.contains` over a list of procs, and the same for any item `==` cannot compare (§3.3).
- `missing argument from of list.slice`, and `to is named-only` for `list.slice(names, 0, 2)` with the hint `pass it by name: to=2` (§3.7).
- `expected proc(x: Card) -> bool, found proc(c: Card) -> str`, for a `keep` that returns a `str`, with the note `parameter keep of list.filter takes a proc(x: Card) -> bool`; the same for a proc of another parameter type, of a second parameter or of a `~` one, and for `list.filter([ Stage.Review, Draft ], is_bug)`, whose `T` is `Stage`: `expected proc(x: Stage) -> bool, found proc(c: Card) -> bool`.
- `expected proc(x: Card) -> U, found proc(c: Card)`, for an `f` that returns nothing, several values or `!`, or a value that is no proc, with the note `parameter f of list.map takes a proc(x: Card) -> U, where U is the type of the one value it returns`. Hint: `return one value from it, as in name :: proc(x: Card) -> str { … }`.
- `expected proc(x: Card) -> K, found proc(c: Card) -> bool`, for a `sort_by` key that is no `str` or number, with the note `parameter key of list.sort_by takes a proc(x: Card) -> K, where K is a str, an int or a float`. Hint: `return the str or number to sort by, as in name :: proc(x: Card) -> str { … }`.
- `expected proc(x: Card) -> bool, found claude.Agent`, for an agent where a proc goes (§6.4).
- `expected int, found Stage?`, for `n: int = list.find([ Stage.Review, Draft ], open)`.
- `cannot infer the item type of an empty list`, for `list.map([ ], title)` (§2.3).
- `missing argument keep of list.filter`.
- `std namespace list has no member "pushh"`, whose hint is the member it is close to, `did you mean "push"?`; `list.push is a function`, for `list.push` read without a call. Hint: `call it: list.push(…)`.
- `unknown name "push"`, for a bare `push(…)`. Hint: `push is in std:list: list.push`, with the file's `as` name for `std:list`; the same for `concat`, `sort`, `reverse`, `unique`, `map`, `filter`, `any`, `all`, `find` and `sort_by`, and `contains is in std:str and std:list: str.contains or list.contains` for a bare `contains` and `slice` (§14.19).
- At load: `list.map() cannot run at load: it reaches a $ command at daemon.afk:4, through list.map -> shout`, for a proc it calls that does not only compute; `a constant must be known at load: the proc value PICK is not`, for a proc value held in a constant; `list.map() failed at load: <reason>`, for a proc that fails; and `list.map() ran past the load's 1000000 steps`.
- Fails the run: the proc's own failure, with its reason.
- `list is not imported in this file` (§12.5).

### 14.25 `map`

| Signature | Does | At load |
| --- | --- | --- |
| `map.keys(m) -> list[K]` | the keys of map `m` in byte-wise order | yes |
| `map.values(m) -> list[V]` | the values of map `m`, in the order of its keys | yes |
| `map.has_key(m, key) -> bool` | whether map `m` holds `key` (§3.3) | yes |
| `map.delete(mut m: map[K, V], key: K)` | removes `key` from the caller's `m`, as a `mut` argument changes it (§4.4); a statement only | no |

- **`keys` lists a map's keys in byte-wise order, and `values` its values** in that same order. `keys` of a `map[K, V]` is a `list[K]`: an enum key comes back as its enum's member, which a `match` or a call taking the enum reads. `values` of a `map[str, float]` is a `list[float]`, and `keys` of a `map[Target, float]` a `list[Target]`. Each gives a new list and leaves the map as it was.
- **`has_key` tells whether a map holds a key.** `key` is typed as the map's key type, so a `Member` takes the map's enum, `map.has_key(counts, Staging)` for a `map[Target, int]`, and a `str` key for one keyed by an enum, or a member for one keyed by `str`, is an error (§2.3).
- **`delete` removes a key from the caller's map** as any `mut` argument changes its variable (§3.7): `m` is written `mut`, and is a local, or a field or an item of one, of any map type, whose key type is the `K` of the call. `key` is typed as `K`. A key the map lacks is no fault and changes nothing, so `delete` never fails. It is a statement, as `list.push` is (§14.24), and gives no value. It does not run at load (§5.2), since it changes a variable, so a proc a constant calls that deletes is refused as one that pushes is.
- **None of the four opens a node** in the run tree, and `keys`, `values` and `has_key` run at load, so a constant may call each, `NAMES :: map.keys(OWNERS)`.
- **`map` stays the type's name** in a file that imports `std:map`: `map[str, int]` is the type where a type is written, which the parser reads only where a `[` follows it, and `map.keys` the package's function, as `list` is beside `std:list` (§14.24). A local named `map` is refused where the file imports the package.

```afk
import "std:bool"
import "std:int"
import "std:io"
import "std:map"

Target :: enum { Staging, Production }

drop :: proc(mut dirs: map[str, str], name: str) {
  map.delete(mut dirs, name)
}

main :: proc() {
  mut dirs := { shop: "/srv/shop", blog: "/srv/blog — ブログ", docs: "/srv/docs" }
  drop(mut dirs, "shop")
  map.delete(mut dirs, "nobody")
  for name in dirs |> map.keys {
    io.println("#{name}: #{dirs[name] ?? ""}")
  }
  mut counts: map[Target, int] = { Staging: 1, Production: 2 }
  map.delete(mut counts, Production)
  io.println(
    "#{int.to_str(len(map.values(dirs)))} dirs, #{bool.to_str(map.has_key(counts, Staging))} #{bool.to_str(map.has_key(counts, Production))}",
  )
}
```

It prints `blog: /srv/blog — ブログ` and `docs: /srv/docs`, then `2 dirs, true false`: `shop` went through `drop`'s `mut` parameter, a key the map lacked changed nothing, and `Production` went by its member.

**Errors**

- `expected a map, found list[str]`, for `map.keys(names)`, `map.values(names)`, `map.has_key(names, "a")` and `map.delete(mut names, "a")`; and `expected a map, found str`, for `map.keys("x")`.
- `expected str, found int`, for `map.has_key(m, 3)` on a `map[str, int]`, with the hint `write "3"`; `expected Target, found str`, for `map.has_key(counts, "Staging")` on a `map[Target, int]`, with the hint `write Staging`; the same for the key of `map.delete`.
- `m of map.delete is mut, so the call changes it`, for `map.delete(m, "k")`. Hint: `write map.delete(mut m, …)` (§3.7).
- `` `m` is not mut ``, for `map.delete(mut m, "k")` onto a local or a parameter not declared `mut` (§4.4). Hint: `declare it mut m := …` for a local, and for a parameter as it is written with `mut` in front, `declare it mut m: map[str, int]`. For a constant, `` `OWNERS` is not mut ``, with the hint `copy it into a local with mut copy := OWNERS, and pass that` (§3.7).
- `map.delete returns nothing, so it is a statement only`, for `n := map.delete(mut m, k)`. Hint: `call it on a line of its own`.
- `missing argument m of map.keys`, and `missing argument key of map.delete`, for a call without it.
- `std namespace map has no member "key"`, whose hint is the member it is close to, `did you mean "keys"?`; `map.keys is a function`, for `map.keys` read without a call. Hint: `call it: map.keys(…)`.
- `unknown name "keys"`, for a bare `keys` call. Hint: `keys is in std:map: map.keys`, with the file's `as` name for `std:map`; the same for `values` and `has_key`. A bare `delete_key` call is an unknown name with no hint: it is `map.delete(mut m, key)`.
- `map is not imported in this file` (§12.5).

### 14.26 `result`

| Signature | Does | At load |
| --- | --- | --- |
| `result.is_ok(r: result[T, E]) -> bool` | whether `r` is an `Ok` | yes |
| `result.is_err(r: result[T, E]) -> bool` | whether `r` is an `Err` | yes |

- **Any `T` and `E`.** `r` is a result of any value and error type, a call's or a local's: `result.is_err(int.from_str(s))`, `result.is_ok(fs.write_file(path, text))`. A value that is not a result is an error naming it, and a `result[T, E]?` is read with `??` or tested against `nil` first.
- **Both never fail, change nothing and open no node.** They run at load (§5.2), so a constant may call them, `GOOD :: result.is_ok(int.from_str("443"))`. They are called, never read as values (§14.1).
- **`result` stays the type's name** in a file that imports `std:result`: `result[int, str]` is the type where a type is written (§2.13) and `result.is_ok` the package's function, as `list` is both (§14.24).
- **Without the import** a call is `result is not imported in this file` (§12.5), once per file. A file without it may name a local `result`, which is then the local.
- **No local, parameter or declaration is named `result`** in a file that imports the package (§12.6): it is `` `result` is already the package std:result ``. `import "std:result" as results` keeps the name free.

```afk
import "std:fs"
import "std:int"
import "std:io"
import "std:result"

main :: proc(args: list[str]) {
  for a in args {
    if a |> int.from_str |> result.is_err {
      io.eprintln("not a number: #{a}")
    }
  }
  written := fs.write_file("notes — 日本.md", "本文 ✓\n")
  if written |> result.is_ok {
    io.println("wrote the notes")
  }
}
```

It reports each argument that is not a number on stderr, then writes `notes — 日本.md` and prints `wrote the notes` when that worked.

**Errors**

- `result is not imported in this file` (§12.5). Hint: `add import "std:result"`.
- `expected a result, found int`, for `result.is_ok(3)`; for a `result[int, str]?` the type reads `result[int, str]?`, with the hint a missing value gets.
- `std namespace result has no member "is_okay"`, whose hint is the member it is close to, `did you mean "is_ok"?`; `result.is_ok is a function`, for `result.is_ok` read without a call. Hint: `call it: result.is_ok(…)`.

### 14.27 `duration`

| Signature | Does | At load |
| --- | --- | --- |
| `duration.to_str(d: duration) -> str` | `d` as text, in at most its two largest units | yes |

- **A `duration`'s own package.** `import "std:duration"` binds `duration` beside the type, as `import "std:bool"` binds `bool` (§14.9). Where a type is written, `duration` is the type, imported or not; `duration.<name>` in an expression is the package. Imported `as span`, the package is read as `span.to_str`, and `duration` is still the type. Without the import, `duration.to_str(d)` is §12.5's missing-import error. The section is numbered after the others so that no section moves (§14.9 holds the packages of the other primitives).
- **`duration.to_str(d)` writes at most the two largest units**, the second left out when it is zero. It is rounded half up to the smaller unit it shows, and a value that rounds up into the next unit is written in that one, so 59.5 seconds is `1m`. A measured time, such as a result's `duration`, is first rounded half up to the millisecond. A negative duration is its size after a `-`, as in `-1m30s`, and zero is `0ms`. So `duration.to_str(1h + 59m + 31s)` is `"2h"`, `duration.to_str(59600ms)` is `"1m"` and `duration.to_str(-90s)` is `"-1m30s"`. The text is the same at load and in a run, and it reads back as a duration literal of the rounded value. It cannot fail, so it returns no error.

| Duration | `duration.to_str` gives |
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

- **It is only called**, never a value (§6.4): of the conversions to text, `int.to_str`, `float.to_str` and `bool.to_str` alone are also procs (§14.1).
- **No local, parameter or declaration is named `duration`** in a file that imports `std:duration` (§4.3, §12.6), as with `bool` (§14.9): it is `` `duration` is already the package std:duration ``, while `duration` where a type is written stays the type. To keep the name for a local, import the package `as` another name, `import "std:duration" as span`.
- It runs at load (§5.2): `TOOK :: duration.to_str(1h + 59m + 31s)` is a constant of `"2h"`. It opens no node in the run tree.

<!-- validate: steps -->
```afk
took := 1h + 59m + 31s
label := took |> duration.to_str
$ echo took #{label}, or #{duration.to_str(-90s)} short — 日本 ✓
```

The `$` line prints `took 2h, or -1m30s short — 日本 ✓`.

**Errors**

- `duration is not imported in this file` (§12.5). Hint: `add import "std:duration" at the top of the file`.
- `expected duration, found int`, with the note `parameter d of duration.to_str takes a duration`, for `duration.to_str(90)`. Hint: `a duration has a unit: write 90s or 90m`.
- `missing argument d of duration.to_str`, for `duration.to_str()`.
- `std namespace duration has no member "parse"`. Hint: `its members are to_str`, or the member it is close to, `did you mean "to_str"?`.
- `duration.to_str is a function`, for `duration.to_str` read without a call. Hint: `call it: duration.to_str(…)`.

### 14.28 `test`

| Signature | Does | At load |
| --- | --- | --- |
| `test.fake_sh(command: str, answer: result[str, afkd.Process_Error])` | in a test, answers every `sh`, `exec` and `$` line whose command matches `command`, and runs nothing (§19.6) | no |
| `test.fake_http(url: str, answer: result[net.Http_Response, net.Http_Error])` | in a test, answers every `net.http_get`, `net.http_post` and `net.http_request` whose URL matches `url`, and sends nothing (§19.6) | no |
| `test.fake_fs(files: map[str, str])` | in a test, sets files into the test's own in-memory file system, which every `fs` call but `fs.temp_dir` and `fs.lock`, and `path.abs` and `path.home`, read and write instead of the disk (§19.6) | no |

- **The package only a test calls.** `import "std:test"` binds `test`, the one package bound by a reserved word (§2.5): `test` before a `.` is the package, and before a string at the top level it is still a test block (§19.1). `import "std:fs" as test` is the reserved-word error as before, and so is any other name `test` stands for. Its calls are statements only, and a test block's body alone may make one (§19.6).
- **`test.fake_sh(command, answer)`** sets a fake: from that call to the end of the test, a command that `command` matches is not run but answered with `answer`. `command` is text in which `*` is any text and every other character is itself, and `answer` is an `Ok` of the text the command printed, or an `Err` of how it failed (§19.6). A test that calls it is a faked test (§19.3).
- **`answer` is a `result[str, afkd.Process_Error]`.** `Ok("text")` answers with an `afkd.Process_Result` whose `stdout` is `text`, whose `stderr` is `""` and whose `duration` is `0s`. In `Err({ … })` the brace literal is an `afkd.Process_Error` and not a map, typed there alone (§2.9): its keys are `code` (an int, `1` by default), `message` (`exit status <code>` by default), `stdout` and `stderr` (`""` by default), and its `duration` is `0s`. Any other key is an error.
- **`test.fake_http(url, answer)`** sets a fake for the network: from that call to the end of the test, a `net.http_get`, `net.http_post` or `net.http_request` whose URL `url` matches sends nothing and is answered with `answer`. `url` is matched as `command` is, `*` any text and every other character itself, against the whole URL and whatever the call's method (§19.6). A test that calls it is a faked test (§19.3).
- **Its `answer` is a `result[net.Http_Response, net.Http_Error]`.** In `Ok({ … })` the brace literal is a `net.Http_Response` and not a map, and in `Err({ … })` a `net.Http_Error`, each typed there alone (§2.9). The `Ok` literal's keys are `status` (an int), `body` (a str) and `headers` (a `map[str, str]`, `{ }` by default); `status` and `body` are written. The `Err` literal's one key is `message` (a str), written. Any other key is an error, and so is a missing one.
- **`test.fake_fs(files)`** writes files into the test's file system: `files` is a `map[str, str]` of paths to the text of each file, written in the byte-wise order of the paths, each with the directories missing above it (§19.6). A path that cannot be written, `"/d/f"` under a file `"/d"`, fails the test: `test.fake_fs could not write /d/f: Not a directory (os error 20)`. A test that calls it is a faked test (§19.3), and so is one that calls any other `test.*` function: each has the file system, empty but for `/home/test`, whether or not it calls `test.fake_fs`.
- **It returns nothing and never fails the run by itself** (§4.13). It does not run at load (§5.2): a constant, a setting and a parameter's default may not call it.

The import is the test's alone, which a load that reads no test does not see, so the example is a fragment:

```afk fragment
import "std:test"

head :: proc() -> str {
  r := $ git rev-parse HEAD
  if Ok(out) := r {
    return out.stdout
  }
  "unknown"
}

test "the head is read from git" {
  test.fake_sh("git rev-parse *", Ok("9f2c1ab 日本\n"))
  if head() != "9f2c1ab 日本\n" {
    fail("got #{head()}")
  }
}

test "a failing git is read as unknown" {
  test.fake_sh("git *", Err({ code: 128, message: "not a repository" }))
  if head() != "unknown" {
    fail("got #{head()}")
  }
}
```

Both tests pass, and no `git` runs. The network is faked the same way:

```afk fragment
import "std:net"
import "std:test"

latest :: proc() -> str {
  match net.http_get("https://api.example.com/v2/latest") {
    Ok(r) => r.body
    Err(e) => e.message
  }
}

test "the latest is read from the API" {
  test.fake_http("https://api.example.com/*", Ok({ status: 200, body: "v2 日本" }))
  if latest() != "v2 日本" {
    fail("got #{latest()}")
  }
}

test "a refused connection is read as its message" {
  test.fake_http("https://api.example.com/*", Err({ message: "connection refused" }))
  if latest() != "connection refused" {
    fail("got #{latest()}")
  }
}
```

Both tests pass, and nothing is sent.

**Errors**

- `test.<name> is only for tests`, at a `test.*` call outside a test block (§19.6). Hint: `call it in a test block`.
- `afkd.Process_Error has no field "<name>"`, at a key of an `Err({ … })` answer that is not `code`, `message`, `stdout` or `stderr`. Hint: the nearest field, `did you mean "code"?`, or `its fields are code, message, stdout and stderr`.
- `net.Http_Response has no field "<name>"`, at a key of an `Ok({ … })` answer of `test.fake_http` that is not `status`, `headers` or `body`, and `net.Http_Error has no field "<name>"`, at a key of its `Err({ … })` that is not `message`. Hint: the nearest field, `did you mean "status"?`, or `its fields are status, headers and body`.
- `net.Http_Response is missing field "status"`, for `Ok({ body: "" })`, and `net.Http_Error is missing field "message"`, for `Err({ })`, at the literal; with two missing, `net.Http_Response is missing fields "status" and "body"`. Hint: `add status: … to the literal`.
- `expected int, found str`, for `Err({ code: "2" })` and `Ok({ status: "200", body: "" })`; `expected str, found int`, for `Err({ message: 2 })`, `Ok(3)` and `Ok({ status: 200, body: 1 })`; `expected afkd.Process_Error, found str`, for `Err("boom")`; `expected net.Http_Response, found str`, for `test.fake_http`'s `Ok("text")`, and `expected net.Http_Error, found str` for its `Err("boom")`.
- `expected map[str, str], found list[str]`, for `test.fake_fs(["a"])`, and `expected str, found int`, for `test.fake_fs({ "/a": 1 })`.
- `test is not imported in this file` (§12.5). Hint: `add import "std:test"`.

## 15. Daemon configuration

The daemon's settings are in the `daemon` block of package main.

### 15.1 The `daemon` block

```text
daemon_block = 'daemon' body                                 (§5.3)
```

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `runs_dir` | `str`, an absolute path | the state directory's `runs/` | the root every service's runs live under, `<runs_dir>/<identity>/<run id>/` |
| `listen` | `str`, a numeric `host[:port]` | no TCP endpoint | the address `afk top` and the CLI reach the daemon at over TCP |
| `password` | a non-empty `str`, or `nil` | required with `listen` | what a TCP client logs in with |

- **One, in main.** A config has at most one `daemon` block, at the top level of a file of package main. It is a settings body, not a declaration, and it stands after the file's imports like a declaration (§12.4).
- **`listen`** binds one numeric address: a port left out is `8788`, and an IPv6 address takes brackets for an explicit port, `[::1]:9000`. A host name is not resolved: the daemon starts without its TCP endpoint and prints why. The endpoint is bound once, at startup; a reload notices a changed `listen` or `password` and says so, and only a restart of afkd binds the new one.
- **`listen` needs a `password`.** The one way to bind without one is `password nil`, the literal `nil` written as the value, which opens the endpoint unauthenticated, and which `afk lint` reports (`password-nil`).
- **Nothing computed opens the endpoint.** A `password` that is `nil` at load, a `str?` constant or an `env.get` of an unset variable, is an error, which names the variable when the password reads one and is otherwise `password is nil at load`. So is a `nil` written into the value, as in `env.get("AFKD_PASSWORD") ?? nil`, whatever the environment holds.
- **An empty password** is an error, written, held by a constant, or read from a variable that is set but empty. `password none` is an error whose hint writes `nil`, and `password "none"` is an ordinary password of four letters.
- **`runs_dir`** moves every service's runs. After a reload that changes it, a stopped service writes its next run under the new root once it is started, and a running one restarts on it as soon as it has no run in flight, a run in flight finishing under the old root.

```afk
import "std:env"

daemon {
  runs_dir "/srv/afkd/runs"
  listen   "0.0.0.0:8788"
  password env.get("AFKD_PASSWORD")
}
```

**Errors**

- `` a `daemon` block belongs in package main ``, outside it. Hint: `move it into a file of the entry file's directory`.
- `` only one `daemon` block ``, with the note `the first is here (daemon.afk:1)`. Hint: `merge their settings into one block`.
- `the daemon block is declared at the top level, not inside a proc or slot` (§5.4).
- `listen needs a password`. Hint: `set password, or password nil to bind unauthenticated`.
- `password takes a str or nil, not none`, with the note `password nil binds the TCP endpoint unauthenticated, and a quoted "none" is a literal password`. Hint: `write nil`.
- `a computed password cannot be nil`, with the note `only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint`. Hint: `set the variable the password reads and drop the ?? nil, or write password nil to bind unauthenticated`.
- `password is nil: AFKD_PASSWORD is unset`, with the same note. Hint: `set AFKD_PASSWORD, or write password nil to bind unauthenticated`.
- `password is nil at load`, for a `nil` that reads no environment variable, such as a `str?` constant, with the same note. Hint: `set a password, or write password nil to bind unauthenticated`.
- `password is empty`, for a password written or held empty. Hint: `set a non-empty password, or password nil to bind unauthenticated`.
- `password is empty: AFKD_PASSWORD is set but empty`, for a variable that is set but empty, with `password is empty`'s hint.
- `runs_dir takes an absolute path, not "runs"`. Hint: `start it with /; a relative path, "." included, is an error here`.
- `unknown setting "<key>" for daemon`. Hint: `did you mean "listen"?`, or `its settings are runs_dir, listen or password`.
- Warning: `password nil binds the TCP endpoint unauthenticated`, with the note `anyone who reaches the listen address controls afkd`. Hint: `restrict listen to a trusted address, or set a password`.

## 16. Load-time validation

Everything this reference lists as an error is checked before anything runs. A config with one error does not load.

### 16.1 When it runs

- **`afk validate [PATH]`** checks the config, reports every error, and exits non-zero when it found one. It prints no warning.
- **`afk lint [PATH]`** runs `afk validate`'s checks, then reports every warning as its rule's finding (§16.4), and exits non-zero on any.
- **The daemon** checks the config when it starts, and refuses to start on an error.
- **A reload**, from `afk reload`, `afkd.reload()` or a `SIGHUP`, checks the new config first. One that fails leaves the running config in place, and the reload says so: `Reload failed · <why> · previous config still active`. One that passes applies between runs: a service it adds starts as its `autostart` says, a running service whose definition changed restarts on the new one at once when idle and otherwise the moment its run in flight ends, never cutting it short, and a stopped one stays stopped on it.
- **`afk doctor [PATH]`** runs the same checks, prints no warning either, then probes the host: the programs the config needs, the jail backend, and every skill name in each place it may be found.
- **`afk fmt`** formats any file that parses, whether or not it loads, and reports a syntax error in the shape below.

### 16.2 The diagnostic shape

Each finding of the language's checks is printed as:

```text
selfdev/selfdev.afk:112:5: error: unknown name "buidler"
    buidler(prompt(build))
    ^^^^^^^
  hint: did you mean "builder" (selfdev/selfdev.afk:41)?
```

- **The headline** is `file:line:col: error: message`, or, from `afk lint`, `warning: <rule>: message`, the file shown by its path from the config root. The source line follows, then a caret under the code at fault, then any `hint:` and `note:` lines. A label that points at another place says where, `(file:line)`.
- **Every finding, in one pass.** A load reports all its errors, not only the first, and errors in one package do not hide those in another.
- **One mistake, one error.** A value that already failed is not reported again; a constant or a local of the wrong type is reported at its first use, once per type it is used as; a misspelt field, setting or argument is not also reported missing; and a struct field whose type did not read takes whatever a settings body sets it to.
- **In order.** The findings print sorted by file, then by position.
- **Capped per file.** Past 200 errors in one file, the rest are one line, `... and <n> more in <file>`, in `afk validate` and `afk fmt` alike.
- **The verdict** follows the findings: `✓ <path>: valid`, or `✗ <path>: invalid — <n> errors`.
- **`--log-format json`** writes one JSON object per finding instead, uncapped, with the fields `file`, `line`, `col`, `end_line`, `end_col`, `severity`, `message`, `hints`, `notes` and `source`.

One warning is not the language's own but `afk lint`'s, read off what the load built: a `claude` agent's unrecognised `model` (§7.2), at its value:

```text
daemon.afk:6:31: warning: unknown-model: unrecognized model `sonet` in agent `writer` — forwarded to the worker as written
writer :: agent(claude) { model "sonet" }
                              ^^^^^^^
  hint: did you mean `sonnet`?
```

### 16.3 Errors by area

The checks, by what they are about, and the sections whose **Errors** lists quote their messages:

| Area | Checks | Sections |
| --- | --- | --- |
| Lexical | UTF-8 and the 4 MiB cap; nesting deeper than 256; comments; separators and continuations; identifiers; numbers, durations and jitter ranges; strings, escapes, backtick strings and interpolation; commas in lists, maps and argument lists | §1 |
| Packages | an entry file missing or not named `.afk`; a `package` line; import paths; directories that are no package; directory names; two packages of one name; cycles; depth past 64; `main`; unknown collections and std packages; plugins not installed, companions imported, manifests older than proto 2; conf packs | §12.1 to §12.5, §13.1, §13.10 |
| Names | unknown names and types; names declared twice; case-only twins; names out of case; reserved words; `_`; names that hide another in scope; definitions out of their place; imports that clash or repeat; std names without their import and recognised misspellings; `as` names; `sleep` | §1.4 to §1.6, §5.1, §5.4, §12.4 to §12.6 |
| Types | every expression, argument, return value and setting value; enums and `Member`; conditions; `T?` and `nil`; `??`; interpolation; struct literals; handles; proc values; comparison and ordering | §2, §3, §5.3 |
| Constants | values not known at load; cycles; faults while evaluating; size and nesting bounds | §5.2 |
| Procs | a path without its value or `return`; a last line that gives nothing; return counts; multi-value calls and destructuring; parameters and defaults; expression statements | §4.2, §4.3, §4.8, §6 |
| Statements | assignment; `if`, `for`, `break`, `continue` and `return`; `if`, `match` and `with` values; `fail`; `$` lines; `parallel`; `with` and `afkd.Scope` | §4 |
| Settings | unknown, repeated and missing keys; values of the wrong type or word; bare words; lists; absolute paths; ranges; run data in a setting; slots in a settings body | §5.3, §10.2, §10.3 |
| Agents | an agent declared as a definition; arguments of another kind; `timeout`; `session=Per_Item` under a trigger that claims nothing; reply fields of another kind; sessions | §7 |
| Jails and queues | a jail that sets nothing; relative paths; capacity; a `priority` setting on a service; a queue weight outside 1 to 1000 | §8, §9 |
| Services | kinds and their imports; `on_run`; slot signatures; `instances` and `description`; `self` | §10, §11 |
| Calls | unknown functions, actions and parameters; arguments by position and name; `sh`; `afkd.*` on the running service, `wait` and `timeout`; a service or lane named by its value, and a literal one the config does not declare; `self` with a `daemon`, and a literal endpoint that is not a `host[:port]`; capacities; plugin values and members | §3.7, §13.5 to §13.7, §14 |
| Habits | words and spellings of other languages | §1.6, §3.3 |
| Daemon and plugins | the `daemon` block and its password; plugin config files | §13.9, §15 |

### 16.4 Warnings

A warning reports something that loads but is likely a mistake. It is an `afk lint` finding, whose message its rule's name leads: no load prints it, it never stops a load, and it never changes `afk validate`'s exit code. `afk lint` exits non-zero on any. The rules are listed in the [CLI reference](../cli.md#afk-lint-path--hold-a-config-to-its-lint-rules), `line-length` among them.

| Rule | Warning | Section |
| --- | --- | --- |
| `digit-grouping` | `<number> has no _ between its thousands`, at an integer or a float's whole part of five or more digits with no `_`, with the hint `write 20_000`, the digits grouped in threes from the right; a number with any `_` is never reported | §1.7 |
| `struct-constant-body` | `write <NAME> as a settings body`, at the name of a top-level constant whose whole value is a literal of a struct a body may name, with the hint `afk fmt writes it so`; a literal with types in brackets, of a generic struct or an alias that takes type parameters, of a plugin's struct, or in code, a list or an expression is not reported, and neither is a literal with a code value for a field (`if`, `match`, `with`, `jailed`, `parallel`, an inline proc, a `$` command, or an empty map holding a comment), one holding or inside a `// fmt: off`, a conf pack's struct, or a constant of a `_test.afk` file (§19.2), which may hold no settings body: only a constant `afk fmt` rewrites is reported | §2.5, §5.3 |
| `unused-value` | `the <type> that <callee> returns is never used`, for a single value that is no `result[T, E]`, and `the 2 values that <callee> returns are never used`. A `result[T, E]` nobody reads is a load error, not this warning (§4.2) | §4.2 |
| `never-runs` | `code after fail(…) never runs`, and the same after a call of a `-> !` proc (`code after die(…) never runs`), `return`, `break`, `continue` and `if/else` | §4.7 to §4.9, §4.5, §6.1 |
| `needless-return` | `this return is the body's last value; write the value alone`, at the `return` (its six letters), with the hint `afk fmt takes it out`. It reports a `return` in tail position: the last statement of a proc's body, and the last statement of each block of an `if`/`else`, each arm of a `match`, a `with` and a `jailed` that is itself in tail position, at any depth, in a top-level proc, a nested proc and an inline proc that writes its `-> T`, whether the arm is a block or `=> return value`. It also reports the bare `return` that ends a declared (`::`) proc that returns nothing, in the same places. Never reported: an early `return` (in an `if` with no `else` that more statements follow, a loop, a `match` that is not the last statement, or one whose value goes to a local), `return a, b`, `return $ …`, `return { … }`, a value with a comment of its own, an inline proc that writes no `->`, whose `return` the type it fits may be what gives its value, a slot, anything inside a `// fmt: off` stretch, and the files of a conf pack. Only a `return` `afk fmt` takes out is reported, as §4.8 says | §4.8 |
| `redundant-as` | `"as <name>" renames nothing: the import binds <name> without it` | §12.4 |
| `too-many-positionals` | `` `<name>` takes <n> positional parameters, and at most 3 read at a call ``, at a proc's name or the name a proc type is the type of, and `a proc type takes <n> positional parameters, and at most 3 read at a call` for one with no name, with the hint `make the rest named-only with ~, or pass them as one struct` | §6.2, §6.4 |
| `too-many-returns` | `` `<name>` returns <n> values, and at most 2 read at a call ``, at the name of a proc, top-level or local, or of a proc type alias, with the hint `return one struct`; two values are never reported, and neither are an inline proc and a slot, which have no name to place it at; a proc type written as a parameter's, a field's or a local's type returns one type (§2.7, §2.14), so it never reaches the limit | §6.1, §2.14 |
| `too-many-lines` | `` `<name>` is <n> lines long, and a proc reads best at 100 or fewer ``, at a proc's name or a slot's key, when its body holds more than 100 lines of code between its braces: a blank line and a line of nothing but a comment are not counted, a string counts as the line it opens on, and a proc declared inside another counts toward it and is held on its own, with the hint `split it into procs that each do one step` | §6.1, §10.3 |
| `unused-mut` | `` `<name>` is mut but never changed ``, at the `mut` and the name of a local, a parameter or a name a `match` arm binds that nothing changes, with the hint `drop the mut` | §4.3, §4.14, §6.2 |
| `unused-parameter` | `` parameter `<name>` is never read ``, at the name of a parameter of a proc, a local proc, an inline proc, a slot or `main` that its body never reads, with the hint `rename it _<name> if it is unread on purpose`, or `drop it: write main :: proc()` for the `args` of a script's `main`. A name that starts with `_` and a `~` parameter are never reported, and a `mut` parameter the proc changes or passes on with `mut` is read | §6.2, §10.3, §18.2 |
| `unused-declaration` | `<name> is declared but never used`, at the name of a top-level constant, a constant written `NAME :: Struct { … }`, a proc, a struct, an enum, a type alias, a jail or a queue that no other place of the loaded config names, with the hint `remove it, or name it where it is meant to be used`. A name is used when any file the load reached names it, bare in its own package or qualified from another, in a service setting, a slot, a default value, a type or another declaration, a test file or test block among them; a use only inside the declaration's own body, as a proc that calls itself, is not one. A service, a `main` proc, the `daemon` block, an agent and anything a conf pack's package declares are never reported | §5.1, §12.6 |
| `unused-import` | `<name> is imported but never used`, `<name>` the import's binding, its `as` name when it has one, at the import's path, with the hint ``remove the line import "<path>"``, the import as written, for a package, plugin or std import whose name nothing in the same file names, in a type, a service setting or a `service(…)` kind as much as in code. Like `unused-value`, the checker reports it as well as `afk lint`. An import of a package or a conf pack that declares a service, or whose own imports reach one, is never reported: importing loads its services whether or not a name is used | §12.4 |
| `proc-reads-no-locals` | `<name> reads nothing of the code around it, so name it with ::`, at the local's name of a `name := proc(…) { … }` that is not `mut`, has no written type and whose proc has every parameter's type written and reads no local or parameter of the code around it, no `self` and no type parameter of its proc, with the hint `name :: <the proc as written>`, or `name :: <its header> { … }` when it spans lines. One passed as an argument, returned or put in a field is not reported | §6.4 |
| `proc-description` | `the description of <proc> has no item for <parameter>`, `<proc> returns <type>, and its description has no Returns paragraph`, `the Returns paragraph of <proc> is not its description's last`, `the Returns paragraph of <proc> has no blank /// line before it` and `Parameters: of <proc> has no blank /// line before it`, at the name of a top-level or local `::` proc that has a description, with a hint that writes the missing item or paragraph. A proc with no description, a type parameter and a proc that returns nothing or `!` are not held to the part that does not apply | §1.2 |
| `sh-duplicates-std` | `this sh command duplicates <function>`, and `this exec command duplicates <function>` | §14.2 |
| `split-duplicates-lines` | `str.split(…, "\n") duplicates str.lines`, and `str.split(…, "\r\n") duplicates str.lines`, at a `str.split` call, written out or piped, whose separator is that string literal, with the hint `str.lines(<text>) splits on \n and \r\n and leaves no empty last line after a final line end`; any other separator, and one that is not a literal, is never reported | §14.19 |
| `push-loop` | `build <list> with list.map`, with the hint `list.map(<iterated>, proc(<item>) { … })`, and `build <list> with list.filter`, with the hint `list.filter(<iterated>, proc(<item>) { … })`, at the head of a `for`, from `for` to the iterated value, over a list with one loop variable, whose body is one statement: `list.push(mut <list>, <x>)` for the first, an `if` with no pattern and no `else` whose block is `list.push(mut <list>, <item>)` of the loop variable itself for the second. `<list>` is a `mut` local declared `= [ ]` in the block the `for` is a statement of. The hint names std:list by whatever name the file binds it as. The rule is this narrow because the inline proc the hint writes carries copies of what it reads and shares no variable with the code around it (§6.4, §14.24), so any other loop is never reported: one whose body changes any other variable, passes a second place with `mut`, reads the list it builds or does more than the one push, one over a range or a map or with two loop variables, a `parallel for`, one nested in an `if` or another block rather than the list's own, and one whose list starts non-empty, is read or changed between its `[ ]` and the loop, or is changed after it | §4.6, §6.4, §14.24 |
| `rebuilt-arm` | `this arm gives back the value it took; write <name> => <name>`, with the hint `write <name> => <name> as the last arm`, at a `match` arm that takes a member apart only to build the same value again, where a last arm that binds the whole value gives it back. The arm has no guard and its pattern is `Member(a, …)`, a plain name in each of at least one place, with no `mut`, `_` or literal; its body is one expression, alone or the only statement of a block, parentheses aside, a call of the same member, `Ok` or `Err` on a result and the matched enum's member on an enum, whose arguments are exactly those names in that order, positional, with no `mut` and no pipe. The `match` gives a value of the type the matched value has, so `Err(e) => Err(e)` over a `result[str, E]` in a proc that returns a `result[nil, E]` is never reported, as `e => e` would give the `result[str, E]`. `<name>` is the pattern's own for a member that carries one value, else the first of `e`, `e2`, `e3`, … that no local, parameter, loop variable or outer arm name where the `match` stands, and no local definition of the file, takes. Of several arms that qualify only the last is reported, since only one can become the last arm, and moving it there changes nothing the `match` does. A `match` with a catch-all arm, `_`, a name or a bare word that binds the whole value, guarded or not, is never reported, nor is a `match` that gives no value, one over a value of no known type, and a bare member or `Ok()`, which has no value to rebuild | §4.14 |
| `sh-interpolation` | `sh pastes #{<expr>} into the command unquoted`, at each `#{…}` of a string literal that is an `sh` call's command (one under `??`, an `if` or a call is not read), and at the call for a `:=` local the command is made of that is given one: the whole argument, or a `#{local}` of the string, followed through the `#{local}`s of other locals it is given, where the local holds only string literals, the `#{name}` of any other local being a paste of its own, with the note `<local> is given #{<expr>} here (daemon.afk:4)`, and the hint that writes the `$` line that runs the same for a call with no options, the `exec` list with the call's options for a call that writes some, or names the safe form. A `#{…}` is not counted where its value is read from the source alone: a constant (§5.2), a local constant (§5.4), a `pkg.NAME`, or a string literal built only of those, followed through the constants they are declared from. The value must be non-empty and hold only ASCII letters, digits, `-`, `_`, `.`, `/` and `:`. A constant whose value reads `env.get(…)` or a call at load such as `os.hostname()` still warns, as such a call written inline does, so the warning is the same on every machine | §4.10, §5.2, §5.4, §14.2 |
| `unknown-skill` | `skill "<name>" is not provided by an installed plugin` | §7.2 |
| `unknown-model` | `` unrecognized model `<model>` in agent `<agent>` — forwarded to the worker as written `` | §7.2 |
| `scratch-dir-bound` | `the run's scratch dir is bound automatically` | §8.1 |
| `work-dir-unbound` | `work_dir "<path>" is not under a path the jail binds` | §8.2 |
| `paused-queue` | `queue "<name>" is paused at capacity 0` | §9.1 |
| `instances-pool` | `a pool of up to N copies behind service(<kind>) adds runs, not capacity` | §10.6 |
| `instances-pool` | `a pool of up to N copies on a lane of capacity 1 never grows` | §10.6 |
| `monthly-day` | `day 31 never runs in a month shorter than 31 days`, and `Fifth_Fri never runs in a month with only four Fridays` | §11.5 |
| `short-webhook-secret` | `webhook secret is shorter than 32 characters` | §11.7 |
| `unread-file` | `<plugin> is a conf pack, which reads no config file, so this file is ignored`, and the same for a plugin that is not installed and a plugin with no config schema | §13.9 |
| `password-nil` | `password nil binds the TCP endpoint unauthenticated` | §15.1 |
| `skipped-service` | `<name> is a service and is skipped when the file runs as a script` | §18 |

### 16.5 The catalogue

Every diagnostic the language's checks raise is in one file, the diagnostics catalogue [`crates/lang/tests/catalogue.txt`](../../crates/lang/tests/catalogue.txt): each raised once, by the smallest config tree that shows it, exactly as `afk validate` prints it. A test keeps the file in step with the checks, so a changed message shows up there as a diff, and every error in it carries a hint unless its message alone is the fix.

## 17. Runtime

### 17.1 When things are evaluated

| Evaluated | What |
| --- | --- |
| at load, and again at each reload | constants, settings, parameter defaults, the values of local definitions, the `daemon` block, plugin config files, the procs a constant, a setting or a parameter's default calls (§5.2), and every call among them of a std function that runs at load, `env.get(…)`, `os.platform()`, `os.hostname()` and the functions that compute from their arguments (§14.1) |
| when a slot runs | the slot's code and the procs it calls, every `env.get(…)`, `sh`, `fs`, `git` and `afkd` call in them, and the arguments of each call that makes a local agent (§7.1) |
| never at run time | names, types, imports and signatures: all fixed at load |

- Nothing a constant or a setting holds depends on a run. Run data exists only as a run slot's parameters and what code passes on from them (§17.2).
- A reload applies between runs: a run in flight finishes on the config it started with (§16.1).

### 17.2 Run data

There is no ambient run. A run's data arrives as its slots' parameters (§10.3), and code passes it on as ordinary values:

| Datum | Reaches | Holds |
| --- | --- | --- |
| `run: afkd.Run` | `on_run`, and each hook that runs after the run (§11.9) | `run.id`, the run directory's name that `afk runs` lists; `run.scratch_dir`, the run's scratch directory; `run.machine`, the machine's name in the organization it joined, or its hostname; `run.service`, the service as `afk trace` takes it before the slash; and `run.instance`, a `str`: the copy's string under `each(LIST)`, its index under `n(N)`, and `"0"` for a service that is not copied |
| `outcome: afkd.Outcome` | each hook that runs after the run, and every service's `on_fail` (§10.3) | the deciding attempt's `duration` and `error` (§11.9); a service's `on_fail` gets the faulted run's own |
| the trigger's payload | as its kind passes it | `changes`, `request`, or a plugin's claimed item (§11.6, §11.7, §11.9) |
| `$AFKD_SCRATCH_DIR` | every command and agent a run slot starts | the run's scratch directory, as `run.scratch_dir` holds it |
| `$AFKD_INSTANCE` | every command of a copy of a pool above one copy, and of each copy of an `each(LIST)` (§10.6) | the copy's index, or its string, as `run.instance` holds it |

- **The scratch directory** is the run's own directory (§10.5), and every jail binds it read-write (§8.1). Its path stays the same for the whole run, whatever directory the code is in.
- `on_start`, `on_stop` and a hook that runs before the run, such as `on_claim`, have no run (§10.3).
- A constant or a setting never reads run data: `run` there is an unknown name (§5.2).

<!-- validate: steps -->
```afk
report := "#{run.scratch_dir}/report — 報告.md"
match fs.write_file(report, "run #{run.id}\n") {
  Ok() => {}
  Err(written) => fail(written.message)
}
$ ./summarise.sh "$AFKD_SCRATCH_DIR" "copy ${AFKD_INSTANCE:-0}"
```

### 17.3 The current directory

- Each run starts in its service's `work_dir`, or in afkd's own working directory when the service sets none (§10.2).
- `with git.worktree(rev)` moves the current directory into the worktree for its block, and back at its teardown (§14.4). `with fs.temp_dir()` moves it into its new directory the same way (§14.3).
- Relative paths resolve against the current directory: `sh`'s and `$` lines' commands and `cwd`, every `fs` path, and `git`'s repository. An agent starts in it.
- A `cd` on a `$` line holds for that line and its continuations only (§4.10). Only `git.worktree` and `fs.temp_dir` move the current directory for the code inside them.
- Inside a jail, the current directory is bound only as the jail's paths grant it: read-write, read-only, or not at all (§8.1). A confined step whose jail does not grant it still starts there, but sees only the paths the jail grants under it, nothing when it grants none, and cannot write in it. The copy of a `with git.worktree(…)` is the exception: it is bound read-write, with its read-only carve-outs.

### 17.4 The child environment

A command or an agent gets the daemon's environment with layers on top, a later layer winning:

1. the daemon's own environment, or inside a jail only the variables its `env` passes (§8.1);
2. the service's `env` setting (§10.2);
3. afkd's variables for the run: `AFKD_SCRATCH_DIR`, which a service's `env` cannot change, and a copy's `AFKD_INSTANCE`, its index under `n(N)` or its string under `each(LIST)`;
4. each enclosing `env.vars(…)` overlay, outermost first (§14.5);
5. an `sh` call's own `env` argument (§14.2).

`env.get(name)` reads layer 1 only, whatever the layers above it set. A plugin the daemon starts for a `jailed` block gets a layer 4 overlay from inside the block only for a name the jail's `env` lists or a layer around the block sets too (§8.2).

```afk
import "std:env"
import "std:git"
import "svc:manual"

deploy :: service(manual) {
  work_dir "/srv/app"
  env      { DEPLOY_ENV: "staging", REGION: "大阪" }

  on_run proc(_run) {
    with git.worktree("origin/master") {
      with env.vars({ REGION: "東京" }) {
        $ ./deploy.sh --env "$DEPLOY_ENV" --region "$REGION" --notes "$AFKD_SCRATCH_DIR/notes.md"
        if Err(e) := sh("./smoke-test.sh", timeout=5m, env={ REGION: "東京-1" }, capture=false) {
          fail("command failed: ./smoke-test.sh (#{e.message})")
        }
      }
    }
  }
}
```

`deploy.sh` runs in the worktree, with `DEPLOY_ENV` `staging` and `REGION` `東京`; the smoke test sees `REGION` as `東京-1`.

### 17.5 Locals and state

- A local lives for one call of the slot or proc that declares it. Nothing in the language persists from one run to the next: state that must survive goes to files, to an agent's conversation (§7.5) or to the tracker.
- A constant is fixed for the load that evaluated it.
- A `parallel` branch reads the outer locals as they were when it started, and never assigns one (§4.11).

### 17.6 Stops, timeouts and teardown

- **Faults.** A run that fails ends with its fault, which names where it happened: `<file>:<line>: <reason>`, the line of the statement that was running, in that statement's file. A fault inside a proc names the proc's line, and reaches every caller unchanged.
- **Teardown.** Every open `with` scope tears down when its block ends, for any reason: success, `return`, `break`, `continue`, `fail(…)`, a fault, a timeout or a stop. Nested scopes tear down innermost first (§4.12).
- **A config's own cleanup.** The `cleanup` of an `afkd.Scope` a config's proc gave (§14.6) runs when its block ends, as a teardown does, and runs as code does under a drain: with a stop that has landed it reads `afkd.is_stopping()` as `true`, and even after an abandon its statements run, not failing at the first with `stopped`. Its commands are bounded by their own timeouts (§4.13). A cleanup that fails fails the run with its fault, unless the block failed on its own, whose fault stands and the cleanup's is written to the run's log.
- **Deferred actions.** `afkd.stop(self)`, `afkd.restart(self)` and `afkd.run(self)` are queued, and sent when the slot's code ends, whether it ended well or not (§14.6). A proc has no service of its own, so a call in a proc on the service that runs it is sent when the slot that called the proc ends.
- **Stops drain.** A stop or a restart of a service during a run, from `afk stop`, the dashboard or `afkd.stop`, and a quit of the daemon, let the run finish. The step that is running is not signalled and runs to its end, and so does every statement after it. A `time.sleep`, and an `afkd.*` call's wait, return at once. `afkd.is_stopping()` is `true` from then on (§14.7), so a loop can end its work instead of running its remaining iterations back to back. No further attempt, poll or claim starts. The run decides its own outcome, and a tracker's hooks run as they would have. Then `on_stop` runs to its end, and the service stops, or starts again after a restart.
- **Lane and lock waits.** A `with queue(…)` block waiting for its place, and a `with fs.lock(…)` block waiting for its lock, are waits too, but they drain like any statement: a drain, including `afk stop`, a restart, a reload and a graceful quit, leaves the run to finish, so it waits for the lane or the lock until it has it, however long that takes, and a quit or a stop waits with it. An abandon or another cancel cuts them: the run ends stopped at the `with`, its block not run (§9.4). A stopped run is not a fault: it runs no `on_fail` and no attempt is counted, and a tracker releases its claim and leaves the item as the run left it, so a running copy's next poll claims it again. `afk runs`, `afk status` and the run's trace read it `stopped`. A run already inside its block drains as above. The wait for a place a `with unqueue(…)` block gave back is a lane wait too: a drain waits for the place, and an abandon cuts it after the block has run, so it fails the run with `stopped while waiting on queue <lane>` once the block has ended. A `cleanup` runs under no cancel, so a lane or a lock wait in it is cut by nothing, as an abandon cuts none of its commands short.
- **Cutting a run.** Only `afk stop --abandon`, on a service that is already stopping, and a second interrupt during a quit cut a run short. An abandon kills the run's process groups, and the run fails with `stopped` at its next statement.
- **Timeouts.** A command's timeout stops that command only: SIGTERM to its process group, then SIGKILL 10 seconds later, and with it all else the command started (§14.2). Whether that fails the run is §4.13's rule: a `$` line on its own does, and a call's result only says so. An agent call that runs past its agent's `timeout` is an `Err`, `timed out after 20m` (§7.3).

- **Parallel branches.** The first branch to fail cancels the others: no further branch starts, each running one fails with `stopped` at its next statement, and their commands and agents get SIGTERM, then SIGKILL 10 seconds later (§4.11), and all a command started is stopped with it (§14.2).

```afk
import "afkd"
import "std:time"
import "svc:interval"

watcher :: service(interval) {
  every 1m

  on_run proc(_run) {
    for _ in 0..<10 {
      if afkd.is_stopping() {
        return
      }
      match sh("curl -fsS http://localhost:5173/", timeout=10s) {
        Ok(_) => return
        Err(_) => {}
      }
      time.sleep(30s)
    }
    $ ./page-oncall.sh "the preview server is down — プレビュー停止"
    _ = afkd.stop(self)
  }

  on_stop proc() {
    $ ./notify.sh "watcher stopped"
  }
}
```

A stop during the loop wakes the `time.sleep`, and `afkd.is_stopping()` is then `true`, so the run returns at the next try instead of running the tries left back to back and paging about a server it stopped watching. Then `on_stop` runs. `afkd.stop(self)` acts once `on_run` has returned.

### 17.7 The run tree

Each run records a tree of what it did, one node per the steps below, each labelled as the config writes it: the call's name, then the arguments it was given, in the order they were written. A string is written escaped, as in source, a number, a duration, a list and a `nil` as their literals, and a map, a struct, a handle, a daemon or any other value that holds fields as `{…}`, so a header or an `env` never shows in a label. A secret a plugin struct's `secret` field holds shows as `***` (§13.3).

| Node | Labelled |
| --- | --- |
| proc call, a struct constant's proc field or call through a proc value | the proc's name and its arguments: `add(1, 10)`, `tidy()`, `lib.tidy()`, `on_done()` (a proc field written in place by its key); a proc passed as an argument by its name, `retry_with(lint, "/srv/app")` (§6.5); a proc written inline (§6.4) by the last name of what holds it and the line it is written on, `review::proc@12("api")`, `on_run::proc@30("web")`, the copies it holds not shown |
| `$` line, `sh(…)` and `exec(…)` | the command, an `exec` list's items shell-quoted where they need it; an `exec` node's detail is `exec` |
| every `git` call but `git.worktree` | a `🔌` call node, `git.fetch("origin", "master")`, with the command it ran beneath it |
| a plugin's action | a `🔌` call node, `kanban.move_to("card-7", at="Top")`, its name the plugin's own, opened once the call has returned |
| agent call | the agent's identity: `reviewer`, `shared.reviewer`, `ship::on_run::critic`, and `main::critic` for a local of a file's `main` (§5.4), never its hidden `main~<escaped stem>`; its detail is the first line of its prompt with any text, and `…` after it when more follows |
| `fs.write_file`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` | the call: `fs.write_file("notes — メモ.md", "meeting notes\n")`, `fs.make_dir("a/b", parents=true)`, `fs.remove_file("missing.txt")`, `fs.copy("docs", "backup")` |
| `time.sleep` | `sleep` and its duration |
| `net.http_get`, `net.http_post` and `net.http_request` | the call, `net.http_get("https://api.acme.example/v1/cards")`, then the status once an answer comes: `… 200`; a status of 400 or more, and a call with no answer, fail the node; the `headers` are `{…}` and the password of a URL's userinfo is `***` |
| `afkd.start`, `stop`, `restart`, `run`, `reload`, `quit`, `set_capacity`, `get_capacity` and `reset_capacity` | the call: `afkd.stop("web", wait=true)`, `afkd.set_capacity("heavy", 3)`; a deferred one closed at once |
| `jailed` | the jail's name, a package's jail by its identity |
| `with git.worktree(…)` | `git.worktree("origin/master")`, its detail the copy's absolute path |
| `with fs.temp_dir()` and `with fs.lock(…)` | `fs.temp_dir()` and the directory it made after it, or `fs.lock("build.lock")` |
| `with` a plugin's scope | a `🔌` call node, `kanban.lock({…})`, holding the block, closed after the teardown |
| `with queue(…)`, `🚦`, and its wait for a place, `⏳`, opened only when it waits | the lane |
| `with unqueue(…)`, `⏏︎`, holding the block's nodes and, last, the `⏳` wait for the place again when it waits | the lane |
| `parallel`, and each branch it started | `parallel` or `parallel(max=N)`, and `branch <i>`, counted from 1 |

- A node holds its children, its wall time and its outcome: ok, failed, killed or skipped. A command's node holds its output's size in lines, and a request's the size of the body it got back.
- A step that fails says why in the trace, once, where it failed: a command's exit status, signal or timeout on its command's node, a `fail` on the node of the proc it was called in, a refused request, scope or `afkd.*` call, an agent's reason (`timed out after 5m`, `ran out of turns`, `no reply`, …) and a plugin's error each on their own. Any other fault holds its reason as the run's own, or its jail's. The proc nodes a fault unwound through close failed and say nothing more.
- `with env.vars(…)` opens no node, since the values it overlays may be secrets. Expressions, `fs.read_file`, `fs.list_dir`, `fs.glob`, `fs.stat`, the `fs` predicates, `env.get`, the `int` and `float` calls, `json.decode` and `json.encode`, `io.read_line`, `io.print`, `io.println`, `io.eprintln` and every `time` call but `time.sleep` open none either.
- The tree is the run's `trace.jsonl`, in its run directory. `afk trace <run dir>` prints it offline as the narration the run wrote: the root line, the steps, what an agent said and the failures, and the dashboard's run view renders it live. A jail, a queue and its wait, a `parallel` and its branches, a `times` loop, a guard and a sleep draw no line, and the steps in them stand where they would. Beside the nodes, `trace.jsonl` holds what the tree does not draw as nodes: the line the run is rooted at, `main` for a script and a slot's key for a service's, with the unit it claimed after it when it claimed one, `on_run(ENG-2011)`; what an agent said, each text as it came; and the failures above.

```text
on_run
  $ echo "inner scratch=$AFKD_SCRATCH_DIR greeting=$GREETING"
  fs.write_file("notes — メモ.md", "meeting notes\n")
  fs.remove_file("missing.txt")
    ✗ fs.remove_file failed: no such file
  $ echo one
  $ echo two
  $ sleep 5
    ✗ sleep 5 failed: timed out after 1s
  add(1, 2)
    $ echo '3'
```

The `fs.remove_file` step failed, and the run went on: its error is a value (§4.13), and its `✗` line says why. The `sleep 5` step is an `sh` call that timed out, and its `✗` line says so.

## 18. Scripts

A script is a `.afk` file run once in the terminal, with no daemon and no config tree. It is written in the same language, with the same agents and std library, and can be kept anywhere and run with arguments.

```afk
#!/usr/bin/env afk
import "ai:claude"
import "std:git"

reviewer :: agent(claude) { model "opus" }

main :: proc(args: list[str]) {
  if len(args) == 0 { fail("usage: do_something.afk <branch>") }
  // Run the review on the host, with no jail.
  jailed unconfined {
    with git.worktree(args[0] ?? "HEAD") {
      match ask reviewer("Review this branch and summarise the risks.") {
        Ok(review) => $ echo #{review} > "$AFKD_SCRATCH_DIR/review.md"
        Err(e) => fail("reviewer: #{e.message}")
      }
    }
  }
}
```

```sh
afk ~/Desktop/do_something.afk feature/x     # or ./do_something.afk feature/x
```

### 18.1 What a script is

- An entry file run by hand is a script when its own top-level declarations hold a `main` proc. `afk FILE [ARGS...]` runs it once in the foreground. So does executing the file through a `#!/usr/bin/env afk` first line (§1.1), since that runs `afk FILE ARGS...`.
- A file with services and no `main` is a daemon config (§12.2). A file with both is one or the other by how it is loaded:
  - **Run by hand**, it is a script. Each service is skipped, with nothing printed, and `main` runs; `afk lint` reports each one at its name (`skipped-service`). Code outside the services cannot name one, since none of them runs. A service's own errors, such as an unknown kind or a missing setting, are still reported, since the file stays a valid daemon file.
  - **Loaded by the daemon**, by `afk validate` or by `afk reload`, it is a daemon config, the entry `daemon.afk` included. Its services load, and `main` is a proc nobody calls, with no warning.
- `afk --install FILE` copies a file into the daemon's config folder, beside `daemon.afk`, validates the config with it there, and reloads a running daemon. It then starts the file's services, those written `autostart false` aside. It copies nothing when the config does not validate with the file or a file of that name is already there. The file joins package main, where each file's `main` is local to it, so any number of installed files may each declare one, and no other file can name it (§12.1).
- A script is loaded alone. It is the only file of its package main, and nothing else in its directory is read: another `.afk` file beside it, broken or not, and a `plugins/` directory beside it never affect it.
- It imports std packages and installed plugins as any file does (§12.5, §13.1). Importing a package (§12.4) or a conf pack (§13.10) is an error.
- It declares constants, structs, enums, type aliases, procs, agents and jails. A queue or a `daemon` block is an error. A service is skipped, as above.
- A script claims nothing, so an agent its `main` reaches, directly or through procs, cannot be `session=Per_Item` (§7.5). Write `session=Shared`, or make a session with the kind's `session`, `claude.session(…)`.
- A script's `main` calls an agent only inside a jail, as a slot of a service does (§8.2): a call of an agent or a session that `main` reaches, directly or through procs it calls by name, outside every `jailed` block, is a load error, `an agent runs unconfined only when the config says so`. Put the call in `jailed unconfined { … }`, or in another jail. A script that calls no agent needs none.
- `afk validate FILE` and `afk doctor FILE` check a script by the same rules.

### 18.2 `main`

- `main` takes its arguments, `main :: proc(args: list[str])`, or nothing, `main :: proc()`. The parameter name is free. A `main` that never reads `args` is the `unused-parameter` warning (§16.4), hinted `drop it: write main :: proc()`, since a `main` that takes nothing is what a script that reads no word is.
- `main` takes no run. The run's scratch directory is `$AFKD_SCRATCH_DIR` in every command and agent (§18.3).
- `args` holds every word after the file's path on the command line, verbatim: flags, `-v` among them, `@` words and empty words included. Only `-v` and `--log-format` may come before the path (§18.3).
- A script whose `main` takes nothing refuses words after its path, so a mistyped call is not silently ignored. It exits 1 before its first statement with `afk: <file> takes no arguments, given <n>`.
- `main` takes no type parameters, `main[T] :: proc()`: it is called once, with nothing to read them from.
- `main` returns nothing. Its parameter takes no default, no `~` and no `mut`: nothing calls `main` with a variable for it to change, and a script changes a copy of `args` in a local, `mut words := args`.

### 18.3 The run

- **One run.** Each invocation is one run, with a fresh run id in the same form as an `interval` run's (§17.2). Its scratch directory is `<temp>/afkd/scripts/<file stem>/<run id>`, under the system's temp directory. `$AFKD_SCRATCH_DIR` holds it for every command and agent, as in a service run (§17.4), so a `$` line writes there.
- **The current directory** is the one afkd was started in. Relative paths, `git.worktree`'s repository and the project's `.afkd/skills` all start there (§17.3).
- **Output.** `$` lines and `sh` calls write to the terminal untagged, their stdout to stdout and their stderr to stderr, as from a shell. `io.print` and `io.println` write to stdout and `io.eprintln` to stderr (§14.11). Once stdout is closed, as when the script is piped into `head`, the next print ends the script with exit 0. So stdout holds only what the script prints. afkd writes on stderr only what went wrong: each failed step with the lines above it, the run's `main`, the procs it ran in and the step, then a `✗ <step> failed: <why>` line under the step, or an agent's end line, `<agent>  failed after <time>: <why>`, which names a deadline it ran past; an agent's own stderr when it did not finish; and the error a failed run ends with. `afk -v FILE` (`--verbose`) adds the narration, every step as a line indented under the proc it ran in, an agent's words and tool calls beneath its line and its end line, `<agent>  done in <time>, <n> turns, <n>k tokens, $<cost>`, with only the figures its reply confirmed, and an agent's own lines that are not events. The lines carry no stamp and no label on a terminal, and are cut at its width, 120 columns when stderr is no terminal. `--log-format json` before the path writes each of afkd's lines as a JSON record naming the script as its `service`, the closing `afk:` lines aside.
- **Input.** `io.read_line` reads a line the user types, or one piped in, after showing its prompt on stderr (§14.11). In a service run, which has no user, it is `nil`.
- **Exit codes.** `main` returning is exit 0, and the scratch directory is removed. `fail(…)` or any other fault of the run prints the reason on stderr and exits 1. The scratch directory is then kept, and its path printed. A load error prints the diagnostics as `afk validate` prints them, all of them on stderr, the verdict line too, and exits 1. So do words after the path of a script whose `main` takes nothing, which print `afk: <file> takes no arguments, given <n>` (§18.2).
- **Interrupting.** Ctrl-C (SIGINT), or SIGTERM, stops the script. The running step's commands and agents get SIGTERM, then SIGKILL 10 seconds later, or at once on a second interrupt. The run then stops: the signalled step fails, or the next statement fails with `stopped`. Every open `with` scope tears down innermost first (§17.6). The exit code is 130, and the scratch directory is kept. SIGHUP is not caught, so closing the terminal ends the script. An interrupt cancels the run rather than draining it: `afkd.is_stopping()` is `false` until it, and the run ends at its next statement (§14.7).
- **What a command leaves.** A script has no systemd scopes, so the end of a command stops its process group only: a process that moved to a group or session of its own lives on. The call does not wait on it: more output is waited for at most 2 seconds after the command's own process ends (§14.2).
- **Confinement.** None, unless the script opens a `jailed` block (§8.2); an agent call needs one, `jailed unconfined { … }` at the least (§18.1). The jail binds the scratch directory, as everywhere. A script started in a directory its `jailed` block does not grant still runs there, but its commands see only the paths the block grants under it, nothing when it grants none, and cannot write in it (§17.3).

A script run with no argument fails at its first statement:

```text
$ afk do_something.afk
afk: do_something.afk:8: usage: do_something.afk <branch>
afk: the run's scratch dir is kept: /tmp/afkd/scripts/do_something/261023-113340
```

### 18.4 Daemon calls

- Every `afkd` call that takes a `daemon` and is given none asks the local daemon, over the control socket the CLI's verbs use, and sends what `afk stop`, `afk queue` and `afk reload` send. `afkd.is_stopping()` takes none and asks no daemon: it reads the script's own run (§14.7).
- **A script names a service or a lane by a string**, as a daemon config does (§14.6, §14.7): `afkd.stop("lunchbox.develop", wait=true)`, `afkd.set_capacity("ops.heavy", 1)`. No load checks the name, since the daemon a script reaches has its own config: the daemon judges it when the call runs. Code outside a script's services cannot name one as a value (§18.1).
- **A call with a `daemon` asks that daemon**, on this machine or another, over TCP as `afk @host stop` does, with the password the call wrote and no other (§14.7). So a script steers a daemon on another machine as it steers its own:

```afk
import "afkd"
import "std:env"
import "std:io"

main :: proc() {
  orion := afkd.connect("orion", password=env.get("ORION_PASSWORD"))

  match afkd.stop("lunchbox.develop", wait=true, daemon=orion, timeout=2h) {
    Ok() => {}
    Err(stopped) => fail("stop on orion: #{stopped.message}")
  }

  match afkd.reload() {
    Ok() => {}
    Err(reloaded) => io.println("reload here: #{reloaded.message}")
  }
}
```

- A service call with `wait=true` waits as in a daemon config, bounded by its `timeout`, and returns `Ok()` however the service settled. One without it returns `Ok()` once the daemon took the action. `afkd.reload()` returns `Ok()` once the daemon applied the reload. `afkd.quit()` returns `Ok()` once the daemon began to quit, and the daemon drains and exits as a SIGTERM makes it (§17.6).
- **Each returns** what the same call returns in a daemon config (§14.6, §14.7), and `Err` of an `afkd.Daemon_Error` for what only a script meets. Its `message` starts with the call, and its `service` is the name a service call was given, and empty for the others:
  - ``afkd.<call>: no afkd daemon reachable at <socket> - start one with `afkd` (or its systemd unit)``, with no daemon running;
  - `afkd.<call>: no service named <name> at <socket>` and `afkd.<call>: no queue named <name> at <socket>`, for a name the daemon has no service or lane by;
  - `afkd.<call>: timed out after 10m waiting on the daemon at <socket>`, in the timeout's own spelling, for a wait the `timeout` ended;
  - `afkd.<call>: the daemon at <socket> did not answer`, for a daemon that went quiet, and `afkd.<call>: the daemon at <socket> closed the connection`;
  - `afkd.<call>: the daemon at <socket> refused it: the daemon is shutting down`, for a daemon that is quitting.
- A call with a `daemon` returns the same errors, naming its `host:port` where these name the socket, and these of its own:
  - ``afkd.<call>: no afkd daemon reachable at orion:8788 - does the daemon's config set `daemon { listen }`?``, for a host that is down or a port nobody listens on, after at most 5 seconds;
  - `afkd.<call>: the daemon at orion:8788 requires a password - write one in afkd.connect(…, password=…)`, for a gated daemon and a call with no password, which never prompts;
  - `afkd.<call>: the daemon at orion:8788 refused the connection: authentication failed`, for a wrong password;
  - `afkd.<call>: "orion:http" is not a host[:port]: the port must be 1 to 65535`, for a computed endpoint that is not one.
- As everywhere, no `afkd` call fails the run by itself: the script decides (§4.13).

**Errors**

- `` a script is a single file: it cannot import the package "<path>" ``, at an `import` of a package in a script, and `` a script is a single file: it cannot import the conf pack "<name>" `` at an import of a conf pack. Its directory is never listed, so neither error suggests one.
- `a script cannot declare a queue` and `a script cannot declare a daemon block`, at the queue's name or at `daemon`.
- `a script's main takes no run`, at `main`, for a `main` with an `afkd.Run` parameter, with the note `the run's scratch directory is $AFKD_SCRATCH_DIR in a $ line`. Hint: `write main :: proc(args: list[str])`, or `write main :: proc()` when the run is its only parameter.
- `a script's main takes () or (args: list[str])`, at `main`, for any other signature. Hint: `write main :: proc()` for a `main` that declares no parameter, else `write main :: proc(args: list[str])`.
- `main takes no type parameters`, at the brackets after `main`. Hint: `remove the brackets after main`.
- `an agent runs unconfined only when the config says so`, at the agent's name in an agent call `main` reaches outside every `jailed` block, with the note `reached from the script's main (kiwi.afk:6)`. Hint: `` put `jailed unconfined { … }`, or another jail, around the call `` (§8.2).
- `a script cannot name the service <name>, which it skips`, at the name, for code outside the services that names one, when a file with `main` and services runs by hand. Hint: `name it from a service's code, or delete main to make this file a daemon config`.
- `session=Per_Item needs a trigger that claims work`, at the argument, for an agent `main` reaches, with the note `agent "coder" is used by the script's main (kiwi.afk:9), and a script claims nothing`. Hint: `write session=Shared, or make a session with claude.session(…)`, or `write session=Shared` for a plugin kind.

**Warnings**

- `<name> is a service and is skipped when the file runs as a script`, at each service's name, once per declared service, when a file with `main` and services runs by hand. `afk lint` reports it, as `skipped-service`, and the run prints nothing.

## 19. Tests

A configuration's procs, such as a commit-message check or a pacer's arithmetic, are tested in the language, beside the code they test. `afk test` runs the tests.

```afk
import "std:str"

check_conventional_commit :: proc(message: str) -> bool {
  message |> str.contains(": ") && !(message |> str.ends_with("."))
}

test "rejects a full stop" {
  if check_conventional_commit("fix: tidy up.") {
    fail("a full stop ends the subject")
  }
}
```

```text
file       = { import_decl } { decl | daemon_block | test_block }
test_block = 'test' string_lit block
```

### 19.1 The test block

- `test "<name>" { … }` at the top level of a `.afk` file declares a test of the file's package. `test` is a keyword (§1.6), read by its spelling only at the top level and only before a string literal: `x.test`, a map's `test:` and a call's `test=` are still names.
- The name is a plain string literal, with no interpolation. Two tests of one package may not share a name, in one file or across the package's files and test files.
- The body is a block run as a proc's with no parameters. A test returns no value: a `return` with one is an error.
- A test is no declaration: it has no name to call and adds nothing to the package's names.

**Errors**

- `a test's name is a plain string`, at the name written with an interpolation. Hint: `a test is named by its text; it cannot interpolate`.
- `two tests of package <pkg> are named "<name>"`, at the second one's name, with the note `the first is here (<file>:<line>)`. Hint: `rename one of them`.
- `a test returns no value`, at the value of a `return`. Hint: `` a test passes when its body ends: write `return` alone, or `fail(reason)` to fail it ``.

### 19.2 Test files

- A file whose name ends in `_test.afk`, `commits_test.afk` beside `commits.afk`, is a test file of its directory's package, whether that is package main, a package of the tree or a conf pack. It is no package file (§12.3): only `afk test`'s and `afk lint`'s loads read one, and a directory holding only test files is no package.
- A test file sees every name of its package (§12.6) and the names its own imports bind. An import in it loads its package as any import does.
- It may hold tests, procs other than `main`, and constants. What it declares is seen only by the test files of its package and by its tests, the test blocks of the package's files included: a package file that names one gets the usual unknown name, and so does another package, which gets `package <pkg> has no name "<name>"` through its import.
- A test file's top-level names share the package's names: a name declared in both a package file and a test file is the `"<name>" is declared twice in package <pkg>` error, in any load that reads tests. Apart from that, the package's other files are unchanged by it, and no test file or test block adds a proc, a service or an instance to the configuration.

**Errors**

- `a test file declares only tests, procs and constants`, at the name of each other declaration of a test file, or at `daemon` for a `daemon` block: a service, an agent, a queue, a jail, a struct, an enum, a type alias, a struct constant or `main`. Hint: `move <name> into a file of the package`, or for `main`, `a test file's procs help its tests; rename main`; for `daemon`, `move it into a file of the package`.

### 19.3 What a test may do

- A test body runs as the proc a constant calls runs at load (§5.2): it may compute from constants, top-level procs and the std functions that run at load, and call `fail(…)` and `inspect(…)` (§19.5).
- Any other thing it reaches is a load error, wherever tests are loaded: `sh`, `exec`, a `$` line, an agent or a session, a `with`, a `parallel`, a local definition, the proc value of a parameter and any std call that does not run at load.
- **A faked test** is the exception (§19.6): a test whose own body calls a `test.*` function (§14.28) may reach `sh`, `exec` and `$` lines, `net.http_get`, `net.http_post` and `net.http_request`, and every `fs` call but `fs.temp_dir` and `fs.lock`, with `path.abs` and `path.home`, in its body and in the procs it calls, and its fakes (`test.fake_sh`, `test.fake_http`) and its file system (`test.fake_fs`) answer each of them, so nothing runs and no disk is touched. Everything else above is still the error.
- The test is checked as a proc's body is (§4, §6), so a type error, an unused value and a call of an unknown name are reported as in a proc. A generic proc a test calls (§6.7) builds no instance of its own: the program's instances are the package files' alone.

**Errors**

- `test "<name>" cannot run at load: it reaches <what> at <file>:<line>`, at the first such thing in the test's body, or at the call of the first proc that reaches one, with `, through a -> b` when that proc reaches it through others, as `` `<call>()` cannot run at load: it reaches … `` says it of a proc called at load (§5.2). Hint: `a proc called at load computes from its arguments, constants and the std functions that run at load; run <what> in a slot`.

### 19.4 Running tests

- `afk test [PATH] [NAME…]` loads the configuration at `PATH`, `daemon.afk` by default, with the test files of every loaded package, and runs each selected test in load order: package main's first, then the other packages by name, a package's files in name order and its test files after them, each file's tests in source order. The first word is the `PATH` only when it ends in `.afk`; every other word is a `NAME`. A test is selected when its name contains any `NAME`, and every test is when there are none.
- A test passes when its body ends, or returns. It fails at its first `fail(…)` or fault, such as a division by zero, a value past a bound or running past the load's steps, with the reason and the file and line of the innermost statement running, which may be in a proc the test called.
- Each test runs on a full step budget of its own, with the reads the constants left, and charges neither the load nor another test.
- It prints a line a test: `ok   <package>  <name>` for a pass and `FAIL <package>  <name>: <reason> (<file>:<line>)` for a failure, the package column as wide as the widest shown, `main` for package main, the file relative to the test's package directory when it is in it, and the reason as written when it spans lines. Then it prints `<n> passed, <m> failed`.
- It exits 0 when every selected test passes, none selected included, and 1 when a test fails, or the load does: a configuration that does not load prints `afk validate`'s card and runs no test. It takes no target and no `--log-format`.
- Every other load skips test files and drops test blocks (§12.3), so a test file that does not load never breaks a configuration, the daemon and `afk validate` among them. `afk lint` reads test files and test blocks and runs none, `afk fmt` formats them as any `.afk` file, and the highlighter paints `test` as a keyword where a string follows it.
- `afk test --update` runs the tests as above, and writes the wants its `inspect` calls found into their files (§19.5). It prints `updated <file>: <n> want(s)` for each file it wrote, after the totals, and exits as a run does, 1 more when a file cannot be written. It belongs to `test` alone: beside any other command it is unrecognised input.

### 19.5 Snapshots and example tests

A test compares a value with what it should be by writing the value out as source, and `afk test --update` writes what the test expects in.

```afk
test "a subject is split" {
  parts := ["fix", "tidy up"]
  inspect(parts, want="[ \"fix\", \"tidy up\" ]")
}
```

- **`inspect(x, want="…")`** writes `x` as afk source on one line, the form a constant of the value is written in (§5.8): `"a\"b"`, `0.92`, `90m`, `[ 1, 2 ]`, `{ blog: 1, "web-ui": 2 }`, `Failed("red", 101)`. Two changes are made to it: a member that carries no values is written `Name`, and a struct the configuration declares lists its fields in declaration order, `Commit_Message{ subject: "fix: x", body: "" }`, under the name the test's package writes it, bare in the package that declares it and `pkg.Name` in any other. The test fails at the `inspect` unless that text is `want`.
- **A statement only.** `inspect` returns nothing, and only a test may call it, directly in its own body, in a loop or an `if` of it too: a proc, one only tests call and one in a test file included, a constant, a setting, a parameter's default and a proc written inline are refused, as one call site there could hand it a different value each time. It is a reserved prelude word (§1.6) that no local, parameter or declaration takes (§12.6).
- **Failing.** A text that is not `want` fails the test at the `inspect`, with the reason `inspect got <text>, want <want>`. A call with no `want`, or a `want=nil`, fails it with `inspect has no want yet, run afk test --update`.
- **`--update`.** Each `inspect` of a test that passes whose `want` is missing or is not what it wrote records its text in place of failing, so its test passes, and the text is written into the file after the run: the value of its `want` argument is replaced by a string literal, or `want="…"` is added after the last argument written inside the parentheses, which a call piped into, `x |> inspect`, takes as `x |> inspect(want="…")`. A call reached twice in one test, in a loop, is held to the text it wrote the first time and fails the test with `inspect got <text>, want <the first text>` when it writes another. A test that fails, or stops before its end, records nothing, and neither does a load that finds an error.
- **What changes.** When the statement that holds the call stands alone on its lines, with no comment on them, those lines are laid out as `afk fmt` prints them, so a formatted file stays formatted. Otherwise only the `want`'s text changes, or `want="…"` is added; and no other byte of the file does.
- **Example tests.** A fenced block written ```` ```afk test ```` in the `///` description of a top-level declaration (§1.2) is a test of its package: its lines, with their `///` taken off, are the body of a test, named `<declaration> (<file>:<line>)`, the file relative to its package's directory and the line the opening fence's, as in `check_conventional_commit (commits.afk:62)`. It sees what any test in that file sees (§19.2), and a block left open ends with its description. A syntax error in it, and a failure, are at their own lines of the comment, and `--update` fills in its `inspect`s there, changing only the text of a `want`, never a line's layout. A fenced block of any other kind in a description, ```` ```afk ````, is shown and not run. Only a load that reads tests builds these tests.

**Errors**

- `inspect is only for tests`, at an `inspect(…)` that is not directly in a test's body: a proc, a constant, a setting, a parameter's default or a proc written inline. Hint: `call inspect in a test block`.
- A test that fails reports `inspect got <text>, want <want>` or `inspect has no want yet, run afk test --update`, at the file and line of the call, as any failure is (§19.4).

### 19.6 Fakes

A test runs the code it tests without running the commands, sending the requests or touching the files that code reaches: it fakes them, with `import "std:test"`, `test.fake_sh(command, answer)` for commands, `test.fake_http(url, answer)` for the network and `test.fake_fs(files)` for the file system (§14.28).

```afk fragment
import "std:test"

stamp :: proc(path: str) {
  _ = exec(["touch", path])
  $ touch #{path}
}

test "a stamp runs no touch" {
  test.fake_sh("touch *", Ok(""))
  stamp("日本/a b")
}
```

The test passes: `exec` is answered as `touch 日本/a b` and the `$` line as `touch '日本/a b'`, both by the one fake, and no `touch` runs. With `Err({ code: 1 })` for its answer it would fail, at the `$` line, which is a statement that got an `Err`: `command failed: touch '日本/a b' (exit status 1)`.

A faked test that reaches files, the network and commands sets all three fakes. This `upgrade` restarts and rewrites each app that is behind, and its test runs it on two apps in an in-memory tree, with the `want`s `afk test --update` wrote:

```afk fragment
import "std:fs"
import "std:list"
import "std:net"
import "std:path"
import "std:str"
import "std:test"

upgrade :: proc() -> list[str] {
  mut upgraded: list[str] = []
  mut latest := ""
  if Ok(r) := net.http_get("https://releases.example.com/latest") {
    latest = r.body |> str.trim
  }
  if Ok(apps) := fs.glob("/apps/*") {
    for app in apps {
      file := path.join([app, "VERSION"])
      current := (fs.read_file(file) |> ok ?? "") |> str.trim
      if current != latest {
        name := path.base(app)
        $ systemctl restart app-#{name}
        _ = fs.write_file(file, "#{latest}\n")
        upgraded = upgraded |> list.concat([name])
      }
    }
  }
  upgraded
}

test "an app that is behind is restarted and its version rewritten" {
  test.fake_fs({ "/apps/api/VERSION": "1.2.0\n", "/apps/web/VERSION": "1.3.0\n" })
  test.fake_http("https://releases.example.com/*", Ok({ status: 200, body: "1.3.0" }))
  test.fake_sh("systemctl restart *", Ok(""))
  inspect(fs.glob("/apps/*") |> ok, want="[ \"/apps/api\", \"/apps/web\" ]")
  inspect(upgrade(), want="[ \"api\" ]")
}
```

The test passes: `api` is behind, so `systemctl restart app-api` is answered by its fake and `/apps/api/VERSION` is rewritten in the tree, and `web` is not touched. No file of the disk is read or written.

- **A faked test** is a test whose own body calls a `test.*` function, anywhere in the body, nested blocks included. A call of one in a proc the test calls does not make the test one, and is the error below.
- **What it may reach.** In a faked test, `sh`, `exec` and `$` lines, `net.http_get`, `net.http_post` and `net.http_request` calls, and the `fs` and `path` calls below, in its body and in the procs it calls, are not load errors (§19.3): each is answered by a fake and nothing runs, is sent or touches the disk. An agent, a session, a `with` (`with fs.temp_dir()` and `with fs.lock(…)` among them), a `parallel`, a local definition and any other std call that does not run at load are the errors they are in any test, and a test that is not faked gets the error for `sh`, `exec`, `$` lines, net calls and `fs` and `path` calls too. Any `test.*` call makes a test faked, so a test that sets only `test.fake_sh` and reaches the network loads, and fails at the call: `no test.fake_http answers <url>`.
- **When a fake applies.** From the moment its `test.fake_sh` or `test.fake_http` call runs to the end of its test: a command or a URL run before any fake is set is unmatched, and no fake outlives its test or is seen by another. The two kinds are separate: a `test.fake_sh` never answers a URL, nor a `test.fake_http` a command.
- **Matching.** `*` matches any text, `/` and spaces included, and every other character, `?`, `[` and `\` among them, is itself. The whole command must match. When several fakes match, the one set last answers, however specific the others are. A `test.fake_http` is matched against the whole URL as the call writes it, before it is percent-encoded, and the method, `GET`, `POST` or any `net.http_request`'s, is ignored: `net.http_post("https://a.test/x", "")` and `net.http_get("https://a.test/x")` are answered by the same fake. A call's `headers`, `timeout` and `body` are evaluated and ignored.
- **The command text.** `sh` matches its `cmd` after interpolation, and its options, `timeout`, `capture` and the rest, are evaluated and ignored. `exec` matches its `argv` joined by single spaces, unquoted: `exec([ "touch", "a b" ])` is `touch a b`. A `$` line matches its text with each `#{…}` quoted as a run quotes it (§4.10): `$ touch #{name}` with a `name` of `a b` is `touch 'a b'`. A matched command runs nothing.
- **An answer is a result** (§14.28): `Ok(text)` is an `afkd.Process_Result` of `stdout` `text`, an empty `stderr` and a `duration` of `0s`; `Err({ code, message, stdout, stderr })` is an `afkd.Process_Error` whose `code` is `1`, `message` `exit status <code>` and output `""` unless the literal gives them, and whose `duration` is `0s`. A call used as a value gives the answer. A `$` statement that gets an `Err` fails the test as it fails a run, with `command failed: <line> (<message>)`. A `test.fake_http` answer is a `result[net.Http_Response, net.Http_Error]` (§14.28): `Ok({ status, body, headers })` is a `net.Http_Response` of that `status`, `body` and `headers`, which is `{ }` unless the literal gives it, and `Err({ message })` is a `net.Http_Error` of that `message`. A net call gives the answer as a value, an `Ok` of the response or an `Err`, whatever its status, as a real one does (§14.17), and an `Err` answer does not fail the test: the code reads it with `match`.
- **A command no fake matches** fails the test, at the statement that ran it, which may be in a proc the test called: `no test.fake_sh answers <command>`. A URL no fake matches fails it the same way, at the net call: `no test.fake_http answers <url>`.
- **The file system.** A faked test has a file system of its own, in memory, fresh when the test starts and dropped when it ends, so no test sees another's files and the disk is never read or written. It is a tree rooted at `/`, which is the test's current directory, so a relative path names the same file as the one with `/` before it. It starts with `/home` and `/home/test`, the directory `path.home()` gives, and nothing else, and `test.fake_fs(files)` writes its files into it, in the byte-wise order of the paths and each with the directories above it that are missing; a second call adds to what the first wrote, and a path written twice keeps its last text. A faked test has it whichever `test.*` function it calls.
- **What the file system answers.** Every `fs` call but the withables, `fs.temp_dir` and `fs.lock`, which stay the `with` error, and `path.abs`, which joins a relative path onto `/`, and `path.home`. Each gives what the real call gives: the same `Ok` values, and the same `fs.Error` `message` and `path` (§14.2), where the host's own text is Linux's, `File exists (os error 17)` for `fs.make_dir` of a directory that exists. A link is followed in the middle of a path and at its end by the calls that follow one, up to 40 links, and `..` goes to the resolved parent. An `fs.Stat` has a `size` of 0 for a directory, and `modified` and `changed` times in the daemon's zone.
- **The clock.** Each write is stamped by a logical clock, which starts at 2000-01-01T00:00:00Z and moves one second after each call that changes the tree: `fs.write_file`, `fs.append_file`, `fs.make_dir`, `fs.remove_file`, `fs.remove_dir`, `fs.copy`, `fs.move` and `fs.symlink`, and each file `test.fake_fs` writes. The entries a call makes or changes get `modified` and `changed` of its second, a move only a new `changed`, and a directory they are in none. `/home/test` and the directories above it have the clock's start.
- **Only a test block sets one.** A `test.*` call anywhere but directly in a test's body, in a loop or an `if` of it too, is refused: a proc, one only tests call and one in a test file included, a constant, a setting, a parameter's default and a proc written inline.

**Errors**

- `test.<name> is only for tests`, at a `test.*` call that is not in a test block, and no other error with it, a constant's own `cannot run at load` among them. Hint: `call it in a test block`.
- `afkd.Process_Error has no field "<name>"`, `net.Http_Response has no field "<name>"`, `net.Http_Response is missing field "<name>"`, `expected int, found str` and the other type errors of an answer, and `expected map[str, str], found list[str]` of the files `test.fake_fs` takes (§14.28).
- `test "<name>" cannot run at load: it reaches <what> at <file>:<line>`, for what a faked test may not reach (§19.3), and for a net call, an `fs` or a `path` call in a test that is not faked: `it reaches net.http_get at …`, `it reaches fs.read_file at …`.
- A test that fails reports `no test.fake_sh answers <command>`, `no test.fake_http answers <url>`, `command failed: <line> (<message>)` or `test.fake_fs could not write <path>: <message>`, at the file and line of the statement, as any failure is (§19.4).
