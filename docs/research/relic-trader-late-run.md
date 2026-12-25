# Relic Trader — late-run offer matching

A local Ironclad A10 observation (floor 44, 24 relics) failed to match
the three ordered exchanges within 512 synthetic candidates. The same
observation now passes all three action checks and replay with the pinned
Ironclad model (bottom option, policy probability 58.43%, 28.82 ms total
in one run). This is replay evidence only.

Only this event uses a bounded 65,536-candidate search with the upstream
trade eligibility filter and versioned named shuffle as a prefilter.
Full event dispatch must still match each displayed exchange exactly.
Missing, repeated or ineligible payments and exhausted searches fail closed.
No game seed or unseen stock is required.

Release build, formatting, Clippy and 85 standard tests passed, including
the late inventory regression and a duplicate payment rejection.
All 28 model smoke tests passed with the original weights.
