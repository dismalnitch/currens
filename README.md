# mamre

The CRDT, currens, and what's built on it:

- `currens`: the engine and its containers (texts, lists, maps, trees), with sync, undo, files and the format;
- `text` (`mamre-text`): a currens text kept in step with a rope, with units, anchors and sections;
- `diamond`: diamond-types' merged edits played onto a rope, as an oracle.

The sum tree and the rope they stand on are [meitar](https://github.com/dismalnitch/meitar), pinned by tag in `Cargo.toml`. Their history up to the split is here too.
