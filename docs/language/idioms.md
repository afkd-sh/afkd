# Writing afk the way afk is written

This page teaches an agent that writes the afk language to write afk, and not Rust or Go in afk's syntax. Where it disagrees with what you remember of another language, the page wins. It lists no signature, so it never falls behind the std: look every one up with `afk doc <package> [<name>]` (see [`afk doc`](../cli.md#afk-doc-path-package-name--look-a-name-up)) and never write one from memory. `afk doc str` lists the names of `str`, and `afk doc str join` shows one in full.

Each wrong form below sits in a `text` fence and each right form in an `afk` fence. A right form is a fragment, not a whole file: `afk validate` accepts it in a file that imports the packages it calls, and `afk lint` passes it there once something in the config names what it declares. The rules behind them are in the [language reference](reference.md).

## The habits agents bring

### A call through the wrong package

A function lives in the package its data belongs to. Joining strings is a `str` call, though the list is what is joined.

```text
text := list.join(names, ", ")
```

<!-- validate: decl -->
```afk
join_names :: proc(names: list[str]) -> str {
  str.join(names, ", ")
}
```

### A list built with `push` in a loop

A list that is one item for each item of another is `list.map`, and one that keeps some of them is `list.filter`.

```text
mut shouted: list[str] = []
for n in names {
  list.push(mut shouted, n |> str.upper)
}
```

<!-- validate: decl -->
```afk
shout :: proc(names: list[str]) -> list[str] {
  names |> list.map(proc(n) { n |> str.upper })
}
```

### `mut` where nothing changes

A local is immutable unless something assigns to it or passes it on with `mut`. Write `mut` for that, and for nothing else.

```text
mut count := len(names)
io.println("#{int.to_str(count)} names")
```

<!-- validate: decl -->
```afk
report :: proc(names: list[str]) {
  count := len(names)
  io.println("#{int.to_str(count)} names")
}
```

### A dropped result

A call that can fail gives a `result`, and a result is read: matched, or dropped on purpose with `_ =`. There is no exception and no error to ignore.

```text
fs.write_file(path, text)
```

<!-- validate: decl -->
```afk
save :: proc(path: str, text: str) {
  match fs.write_file(path, text) {
    Ok() => io.println("saved #{path}")
    Err(e) => fail("cannot write #{path}: #{e.message}")
  }
}
```

### A qualified enum member where the type is known

Where the enum a value must be is known, the member is written bare, as `Sat`. Write it in full, `time.Weekday.Sat`, only where nothing says the enum.

```text
day == time.Weekday.Sat || day == time.Weekday.Sun
```

<!-- validate: decl -->
```afk
is_weekend :: proc(t: time.Time) -> bool {
  day := t |> time.weekday
  day == Sat || day == Sun
}
```

### A needless `return`

The last expression of a body is its value. `return` is for leaving early.

```text
shout :: proc(name: str) -> str {
  return name |> str.upper
}
```

<!-- validate: decl -->
```afk
shout_one :: proc(name: str) -> str {
  name |> str.upper
}
```

### A proc declared apart that one place uses

A proc one call uses is written where it is used, and it reads the locals around it. Declared apart, it has to be handed each of them as a parameter.

```text
is_long :: proc(n: str, limit: int) -> bool {
  len(n) > limit
}

long_names :: proc(names: list[str], limit: int) -> list[str] {
  names |> list.filter(fn.partial(is_long, limit=limit))
}
```

<!-- validate: decl -->
```afk
long_names :: proc(names: list[str], limit: int) -> list[str] {
  names |> list.filter(proc(n) { len(n) > limit })
}
```

## Calls no lint can make

Each pair below loads and lints clean in both forms. Only a reader can tell them apart, so each is left to review.

### A nested call moves to a local on its own line

A chain reads left to right, but a value inside another call's argument still reads inside out. Give that value a name, on its own line, and the outer call reads as one step.

```text
show :: proc(names: list[str]) {
  io.println(str.join(names |> list.unique |> list.sort, ", "))
}
```

<!-- validate: decl -->
```afk
show :: proc(names: list[str]) {
  sorted := names |> list.unique |> list.sort
  io.println(str.join(sorted, ", "))
}
```

### A blank line between the step that fetches and the step that uses it

A fetch is the step that can fail or wait. A blank line after it sets the step that reads what it gave apart.

```text
latest_tag :: proc(url: str) -> str {
  reply := net.http_get(url)
  match reply {
    Ok(r) => r.body |> str.trim
    Err(e) => fail("cannot reach #{url}: #{e.message}")
  }
}
```

<!-- validate: decl -->
```afk
latest_tag :: proc(url: str) -> str {
  reply := net.http_get(url)

  match reply {
    Ok(r) => r.body |> str.trim
    Err(e) => fail("cannot reach #{url}: #{e.message}")
  }
}
```

### A comment over a block says what it does, not how

A reader sees how from the code. The comment above the block says in plain words what the block is for.

```text
errors_of :: proc(results: list[result[nil, str]]) -> list[str] {
  mut found: list[str] = []
  // loop over the results, and push the text of each Err onto found
  for r in results {
    if Err(s) := r {
      list.push(mut found, s)
    }
  }
  found
}
```

<!-- validate: decl -->
```afk
errors_of :: proc(results: list[result[nil, str]]) -> list[str] {
  mut found: list[str] = []
  // collect any errors into strings
  for r in results {
    if Err(s) := r {
      list.push(mut found, s)
    }
  }
  found
}
```

### A `match` binds a short name

A name a `match` arm binds lives for one line. `s` for a `str`, `e` for an error, `n` for a number: a longer one only repeats what the arm already shows.

```text
Stage :: enum { Queued, Failed(str, int) }

describe :: proc(stage: Stage) -> str {
  match stage {
    Queued => "waits"
    Failed(why, _) => "failed: #{why}"
  }
}
```

<!-- validate: decl -->
```afk
Stage :: enum { Queued, Failed(str, int) }

describe :: proc(stage: Stage) -> str {
  match stage {
    Queued => "waits"
    Failed(s, _) => "failed: #{s}"
  }
}
```

### A member in a doc comment is set in backticks

A `///` description names the members, procs and parameters it talks about in backticks, so a reader tells a name from a word.

```text
/// Says whether a build is over: Done is, Queued and Running are not.
```

<!-- validate: decl -->
```afk
Stage :: enum { Queued, Running, Done }

/// Says whether a build is over: `Done` is, `Queued` and `Running` are not.
///
/// Parameters:
///   stage : The stage to look at.
///
/// Returns whether the build is over.
is_over :: proc(stage: Stage) -> bool {
  stage == Done
}
```

## Where each mistake shows up

Three things can catch a mistake: `afk validate` refuses the config at load, `afk lint` flags it on a config that loads, or nothing does until the code runs. A mistake that shows nowhere is the reason this page exists.

| Mistake | Where it shows | What shows |
| --- | --- | --- |
| A call through the wrong package, `list.join` for `str.join` | `afk validate`, at load | an unknown-name error that names the package's members, [§3.6](reference.md#36-field-access-and-indexing) |
| A list built with `push` in a loop | `afk lint` | `push-loop`, [§16.4](reference.md#164-warnings), [§14.24](reference.md#1424-list) |
| `mut` where nothing changes | `afk lint` | `unused-mut`, [§4.3](reference.md#43-locals) |
| A dropped `result` | `afk validate`, at load | the error that a result is never used, [§4.2](reference.md#42-expression-statements) |
| A dropped value that is no `result`, as `len(names)` alone | `afk lint` | `unused-value`, [§4.2](reference.md#42-expression-statements) |
| A needless `return` | `afk lint` | `needless-return`, [§4.8](reference.md#48-return) |
| A qualified enum member where the type is known | nothing, it loads and lints clean | [§2.4](reference.md#24-enums) |
| A proc declared apart that one place uses | nothing, it loads and lints clean | [§6.4](reference.md#64-procs-as-values) |
| A nested call, a missing blank line, a comment that says how, a long `match` name, a member in a doc comment without backticks | nothing, each loads and lints clean | [§1.2](reference.md#12-comments), [§4.14](reference.md#414-match) |
| `list.push` to a key a map lacks, or past the end of a list | run time, where it fails the run | [§14.24](reference.md#1424-list) |

The run-time row is a habit of another language: Go appends to a map's missing key and gets a new list, where afk fails the run. Give the key a list before you push to it.
