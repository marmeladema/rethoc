# Bug 87: unreachable byte tables for the inside of an alternation

## Bug summary

A **memory** bug in the NFA builder: an alternation whose branches start
with distinct bytes got one byte table per `Split` of its chain, and all
but the outermost were unreachable.  Matching is not affected.

- **Pattern**: `\x00z|\x01z|…|\xffz` (256 branches), default settings
- **Expected**: one byte table (1 KiB)
- **Actual**: 254 tables, 254 KiB of the 285 KB the regex reported
  (`rethoc info`); after the fix the regex is 26 KB.  In general k − 2
  tables for k branches with distinct first bytes (`ab|cd|ef|gh|ij`:
  three tables, one reachable).
- **Affected**: every engine's memory (the tables are part of `Regex`),
  with the default settings.

## Root cause

`optimize_byte_tables` visits the `Split`s from the last to the first, so
that the outermost `Split` of an alternation (the last one `hir2postfix`
builds) is replaced by a table first, and its comment said it then marks
the interior states dead.  It never did.  Each interior `Split` of the
chain is a chain of byte leaves too, of one branch fewer, so the loop
replaced it with its own table later, although only the outer table could
reach it any more.

## Fix

Before building tables, the pass marks the states that something other
than a chain `Split` points to, and the start state.  Only a chain marked
so gets a table: the `Split`s inside a chain are reached through it alone.
A chain `Split` that something else also points to is still converted, so
a table reachable another way is kept.  The interior states stay in the
NFA, unreachable, as they did before the fix.

The leaves of every chain are collected on the states as built, and the
tables written afterwards.  The first version of the fix kept the old
loop, which wrote each table before collecting the next chain, from the
last state to the first: it assumed that a later state is an outer one.
The exit of `?` breaks that.  In `(?:ab|cd|ef)?(?:gh|ij|kl)` the `?`
`Split` holds the first alternation and the second one, which `ab`, `cd`
and `ef` also lead to; the second alternation is a later state, got its
table first, and the `?` chain then met a table instead of `Byte` leaves
and stayed a `Split`, while its first alternation, inside the `?` chain,
no longer got a table of its own: a reachable table lost (the review of
the fix found it, in 12 corpus pattern-configurations among them three
OWASP CRS rules; matching on the NFA took twice as long on such a
pattern).  Collected on the states as built, the `?` gets one table of six
entries, and the second alternation keeps its own for the paths through
`ab`, `cd`, `ef`.  Before the fix, the old loop also never gave such a `?`
a single table.

So the tables differ from before in two ways, both with shorter start
closures.  Where an outer chain held an inner one that had its own table,
the outer one now has a table covering both
(`(?:ab|cd|ef)*(?:gh|ij|kl)`: one table of six entries instead of two of
three).  And a `?` chain that stayed a `Split` before now gets a table
while the alternation after it keeps its own: `a?(?:gh|ij|kl)` holds two
tables instead of one, 1 KiB more.  Every leaf covered before is covered
by a reachable table.  On the three corpora (6,239 patterns), 194 regexes
shrink, 1 grows (OWASP CRS 934170, `^(?:json\.)?data:…`, by 2 KiB) and
the others keep their size.

Two `match_tests!` sizes shrink (10,760 to 7,688 bytes together); no
tier or result changes.  Test: for alternations, loops over
them, counts and nested alternations, with and without unrolling, every
table built is reachable from the start state, and sixteen branches give
one table.

## How it was found

Reading `optimize_byte_tables` while fixing Bug 86: its comment says the
interior states are marked dead, and nothing does it.  `rethoc info`
then showed the table count growing with the number of branches.

## What made it hard

- The memory is reported, but no test looked at the number of tables
  against the number of alternations, and `bless_memory.py` records
  whatever the build gives.
- The unreachable tables change no answer and cost no time: only memory.

## Tooling that would have helped

A reachability check on built NFAs (every table and every state the
analyses rely on reachable from the start), run by the tests on the
`match_tests!` patterns.
