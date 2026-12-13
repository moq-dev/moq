# [S] Count kuic grouped stream writes

## Goal

`rs/kuic/benches/streams.rs` gains a grouped-write row family beside
`send_write_size`: the same write sizes (64 B through the largest) on streams
opened in send groups at one and at several distinct group priorities, so `bench/kuic.py count`
measures the send-admission path that moq media actually takes (grouped
headroom checks and ordered grants), not only ungrouped writes.

Found by [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411), whose
admission change could only be counted on ungrouped `send_write_size` rows.

## Plan

- Reuse `send_write_size`'s `WriteSize` cases and `send` helper, opening each
  stream in a send group (`pair.client().send_groups().open(..)`), with a case
  holding member groups at 8+ distinct priorities so headroom depth hits its cap.
- Include a case with the send window near full so writes cross the grouped
  headroom and wait in admission's ordered queue.
- Register the new rows wherever `bench/kuic.py` and `bench/README.md` list
  `send_write_size`, and record base and head counts in the PR's Validation.
