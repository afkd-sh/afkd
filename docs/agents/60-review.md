# Rules for a review

A review is the last reading of a change before it goes in. Its bar is that **nothing poorly
made gets in**. It holds the change to every page here.

## What to read

- What was asked for, point by point.
- The whole diff, every file and every hunk.
- Around each hunk, the code that calls it, the tests that cover it and the docs that describe
  it, so the change is judged in its place.

## What to check

1. **Each thing that was asked for is done.** Start from the request, not from the diff. For
   each point, name the code that meets it and the test that fails without it. A point that is
   put off to a later change is not met.
2. **Nothing else is done.** A change that nobody asked for is a change of its own, apart from
   what [*Tidy what you touch*](00-conventions.md#tidy-what-you-touch) asks for.
3. **The code is correct.** Walk the changed logic with empty input, the limit and one past it,
   the error path, and two things at once. Look for a panic, a race, a leak and a dropped error.
4. **There is no hack.** Each flag, setting, function and path does only what its name says.
5. **Each part has one job** and is in the place where the code around it would put it.
6. **No test, lint or check became weaker.** Look for a looser assertion, a new `#[ignore]`,
   `#[expect]` or `allow`, a skipped check, and a raised entry in a list that only shrinks.
7. **Nothing is half done.** There is no stub, no `TODO`, no dead code and no unused branch.
8. **Every doc and decision record still tells the truth.** Search them for each name that the
   change renames or removes.
9. **Nothing outside the repository is named**, in the diff or in the commit message.
10. **`tools/gate` is green** on the tree that goes in.

## What to do with a fault

- Every fault that the change has is fixed before it goes in, a small one too. A name that
  misleads, a comment that is stale and a sentence that is unclear are faults.
- A fault breaks a rule here, a source that a rule names, or what was asked for. Say which. A
  preference that none of them supports is not a fault, so leave it out.
- A fault that was there before, in code that the change does not edit, gets an issue of its own.
- Write each fault as what is wrong, where it is and what would close it. Name the place by file
  and by function or type, since line numbers move.
- A later round checks that each earlier fault is closed, and reads what changed since. A fault
  that an earlier round missed is still a fault.
