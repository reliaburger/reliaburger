Title: Unverified: a restore or a move replaces a volume that an unknown container still writes to

**What happens.** A container can outlive a killed Bun, and a fresh Bun on a new data directory has no record of it (#3527). If a snapshot is then restored over the app's volume, the container goes on writing to the old copy. The restore removes that copy when it's done, so those writes are lost and nothing reports it. A move away from the node has the same gap, only earlier: the volume is copied while the container still writes to it, so the copy can be torn and everything written afterwards stays behind.

**Evidence, by reading at 0642854bf:**
- `src/bun/agent/commands.rs`, `SnapshotRestore`: the check for running instances asks only Bun's own list.
- `src/grill/snapshot.rs`, `restore`: it renames the live volume aside and the restored copy into its place. Its comment says that the caller must have made sure that nothing runs.
- `src/cluster/move_guard.rs`, `source_refusal` and `target_refusal`: what a node checks before it takes part in a move. Neither looks for a process outside Bun's records.

**Asked for.** Use the check that #3527 adds (which processes have this volume mounted?) in three places, and refuse with the same text: before a snapshot is restored, in `source_refusal`, and in `target_refusal`, which also covers a restore from an archive. For a move, a check at the rename would be too late, because the copy has been made by then. A snapshot only reads, so it doesn't need it.

**Not tested:** everything. Whether Btrfs lets the old copy be removed while a container has it mounted is open. If it doesn't, the restore may fail at its last step instead.

**Searched:** `restore unknown container volume`, `orphaned container restore`. Nothing but #3527.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
