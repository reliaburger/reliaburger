Title: Unverified: a restore or a move replaces a volume that an unknown container still writes to

**What happens.** A container can outlive a killed Bun, and a fresh Bun on a new data directory has no record of it (#3527). If a snapshot is then restored over the app's volume, the container goes on writing to the old copy. The restore removes that copy when it's done, so those writes are lost and nothing reports it. A move away from the node has the same gap: it renames the volume while the container still has it open.

**Evidence, by reading at 0642854bf:**
- `src/bun/agent/commands.rs`, `SnapshotRestore`: the check for running instances asks only Bun's own list.
- `src/grill/snapshot.rs`, `restore`: it renames the live volume aside and the restored copy into its place. Its comment says that the caller must have made sure that nothing runs.
- `src/moves/volume.rs`, `tombstone`: the rename on the node that the app leaves.

**Asked for.** Use the check that #3527 adds (which processes have this volume mounted?) before both renames, and refuse with the same text. A snapshot only reads, so it doesn't need it.

**Not tested:** everything. Whether Btrfs lets the old copy be removed while a container has it mounted is open. If it doesn't, the restore may fail at its last step instead.

**Searched:** `restore unknown container volume`, `orphaned container restore`. Nothing but #3527.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
