# fancy-regex (local patch for NiuMaDev)

Based on upstream `fancy-regex 0.16.2` (MIT license).

## Local patch summary

In `std` builds, `compile_inner` compiles delegated regular expressions into a
single forward `regex_automata::nfa::thompson::NFA` backed by
`BoundedBacktracker` (with lazy `PikeVM` fallback on oversized inputs) and one
thread-local reusable `backtrack::Cache` per calling thread, avoiding per-regex
reverse NFAs, OnePass/Full/Hybrid DFAs, and per-regex `Pool<Cache>` instances
that otherwise multiply heap usage across `syntect` syntax rules.
