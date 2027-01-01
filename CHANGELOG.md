# Changelog

What changed in each Reliaburger release, newest first, and what you have to do to move onto it. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/): each release starts with **Upgrading**, then what it added, changed, fixed and removed, and the known issues it shipped with.

Until 1.0.0 every release is a development release. We keep no backwards compatibility: a release that changes the wire or on-disk format needs a fresh cluster, with no migration ([compatibility before 1.0.0](docs/releasing.md#compatibility-before-100)). So read a release's Upgrading section before you install it.

This file is the short version. The longer records are:

- the [roadmap](docs/roadmap.md#releases-after-010), for everything each release contains and what comes next;
- the [release log](docs/release-log.md), for how each release was qualified and what the soaks found;
- [docs/releasing.md](docs/releasing.md#compatibility-before-100), for the full upgrade steps between each pair of releases;
- the [GitHub release pages](https://github.com/reliaburger/reliaburger/releases), for the binaries and every merged pull request.

## [Unreleased] - 0.4.3

Not released yet: this is what the train carries.

### Upgrading

- 0.4.3 moves the wire protocol from 66 to 67 and the state format from 82 to 83 (67/83), so a 0.4.2 cluster can't roll onto it in place: nodes refuse 66/82 peers and data directories. Start a fresh cluster and carry your configuration over with `relish cluster export` and `relish cluster import`, as [upgrading from 0.4.2](docs/releasing.md#upgrading-from-042) describes. A cluster on a `release-0-4-3` nightly from before this change needs a fresh cluster too ([#3227](https://github.com/reliaburger/reliaburger/issues/3227)).

### Added

- `relish wtf` warns about a move's tombstone whose move didn't complete, as the `move-tombstone-kept` finding: the move was released or needs recovery, so the node keeps the old copy until you remove it, and it may be the replica's last good one. The finding names the move, the volume, its node and size, and the command that removes it once the replica runs healthy. A draining node's `drain-move-released` or `drain-move-unfinished` already covers its tombstone, so that one isn't reported twice. `wtf` reads the cluster's list of moves, so it can't warn about a tombstone whose move has left the list ([#3189](https://github.com/reliaburger/reliaburger/issues/3189)).
- `relish volumes` gives a copy a move left half-moved on its target (`<volume>.move-orphan-<id>`) a reason that names the move and says the copy may be incomplete, where it said the app no longer declares the path; it's still `orphaned`, and `relish wtf`'s `volume-orphaned` warning carries the same reason ([#3189](https://github.com/reliaburger/reliaburger/issues/3189)).

### Changed

- `relish drain NODE --force` also stops a replica that is waiting because no other node can take it. The replica starts nowhere else, so its app runs that many replicas short, on purpose, until `relish uncordon NODE`, and isn't reported as unschedulable meanwhile; a replica another node can take still moves, replacement first. `--force` stops what is waiting when it runs: on a drain that's already forced, `relish drain` stops following (exit 1) once only waiting replicas are left and says to run `--force` again. `relish drain status`, the timeline's `placement.drain_waiting` and `placement.drain_forced` decisions and `relish wtf`'s `drain-waiting`, `drain-timed-out` and `drain-forced-stops` say so, with the scheduler's reason and how many replicas short each app runs ([#3227](https://github.com/reliaburger/reliaburger/issues/3227)).
- A scale-down while a forced drain holds a replica stopped retires the stopped replica, never a running one: an app of two with one stopped, scaled to one by an apply or its autoscaler, keeps its running replica, where the scheduler stopped it too and the app ran none. The same held for a volume replica `--force` stops with its data left in place. Deleting an app forgets its stopped replicas, so an app applied again under the same name starts at its full count. Each entry of `stopped` in `relish drain status -o json` gains `replicas_at_stop` ([#3227](https://github.com/reliaburger/reliaburger/issues/3227)).

### Fixed

- A new leader no longer advises a failover by hand while it waits for the standby node's first capability report: it says it's waiting, and fails over by itself ([#3363](https://github.com/reliaburger/reliaburger/issues/3363)).
- `standby_stale` on a former home ends within one evaluation after a failover, instead of firing on for minutes ([#3364](https://github.com/reliaburger/reliaburger/issues/3364)).
- `relish exec -t` starts the command at your terminal's size, instead of on a 0×0 terminal ([#3334](https://github.com/reliaburger/reliaburger/issues/3334)).
- A node that was an app's standby, and restarted after the standby moved on, now deletes the cuts it had received ([#3368](https://github.com/reliaburger/reliaburger/issues/3368)).
- A gap of one placement poll no longer kills a protected app that has just started, and a process workload reads its writer lease again just before it starts ([#3359](https://github.com/reliaburger/reliaburger/issues/3359)).
- A restore waiting for the old home's writer lease to run out writes to the council about once a lease, not at every renewal ([#3335](https://github.com/reliaburger/reliaburger/issues/3335)).
- A workload owner removes its control socket's directory whenever it exits, instead of leaving it in `/tmp` when it fails ([#3039](https://github.com/reliaburger/reliaburger/issues/3039)).
- Journal lines, error messages, `relish wtf` check descriptions, `--help` text and `relish agent schema` descriptions no longer end with issue numbers such as "(#3352)"; a source rule and a help-text test keep them out ([#3362](https://github.com/reliaburger/reliaburger/issues/3362)).
- `relish wtf` no longer reports `cpu-throttling` for an app that was deleted: each node reports throttling only for apps it still runs ([#3369](https://github.com/reliaburger/reliaburger/issues/3369)).
- `relish secret pubkey --namespace NS` run just after the namespace is committed, on any node, waits up to 15 s for the leader to create its key, then fails with "isn't ready yet; retry", instead of printing nothing; the API answers 503 (`secret_key_not_ready`) for that wait, not 404, and a follower asks the leader ([#3389](https://github.com/reliaburger/reliaburger/issues/3389)).
- The soak's resilience lane no longer fails a daemon set that ends a node loss one copy short. A daemon set runs one copy per node, so the leader's assessment rightly says it needs no replacement (`not_needed`), but the check held it to its whole count: the 0.4.2 gate's V02 fast rerun failed all twelve of the soak's daemon sets for ending at 2 of 3 with node 1 off. The check now expects the count less the lost node's copy ([#3388](https://github.com/reliaburger/reliaburger/issues/3388)).
- A leader that misses one leadership check no longer waits its two minutes again before it fails an app over: it keeps counting within its term, unless it goes more than 30 seconds without a quorum. It logs when it starts to count a node as dead, and when the node is back ([#3440](https://github.com/reliaburger/reliaburger/issues/3440)).

### Known issues

- Nothing yet.

## [0.4.2] - 2026-12-31

When a node dies: a standby copy of a one-replica volume app on a second node, with failover onto it when its node dies, losing no more than the app's stated window; restore from the object store onto any node; recovery rehearsals; and `relish inspect` saying what losing each node would do to an app. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2), [release log](docs/release-log.md#042-when-a-node-dies).

### Upgrading

- 0.4.2 moves the wire protocol from 65 to 66 and the state format from 81 to 82 (66/82), so a 0.4.1 cluster can't roll onto it in place: nodes refuse 65/81 peers and data directories. Start a fresh cluster and carry your configuration over with `relish cluster export` and `relish cluster import`, as [upgrading from 0.4.1](docs/releasing.md#upgrading-from-041) describes. A cluster on a `release-0-4-2` nightly from before this change needs a fresh cluster too ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).
- Volume archives are sealed with the cluster master key: a node with `[storage.snapshots] upload_url` and no `[security] master_key_path` still snapshots, but uploads nothing and says so at start. Archives are named `sha256-<digest>.tar.gz.sealed`, and archives from 0.4.1 and earlier (manifest schema 1) are listed as unreadable; unpack those by hand with `tar -xzf` ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).

### Added

- `[app.x.standby]` with `max_loss` (from `1m` to `24h`): the leader gives a volume app with one replica a standby node, another ready node with its labels and its volumes directory on Btrfs, preferring one with room, and keeps a record of it in the council, tied to the replica's node and ownership epoch, with whether the app would fit there today. A standby node dead for two minutes, retired, or reporting its labels or Btrfs gone hands it on; an app that moves, or whose ownership changes, re-seeds it; an app that lands on its standby makes its old home the standby. It doesn't yet prefer another failure domain (#631). `relish apply` refuses a standby by name for an app with several replicas, an autoscaler, a daemon set, a host-path volume or no managed volume, on a standalone node, on a cluster with no Btrfs volumes, and for an app running on a node without them, and answers 503 while a new leader hasn't heard the nodes' capabilities; such an app is placed only on Btrfs nodes (`no_volume_snapshots` when none can take it), and a policy `default` can't add one. Declaring or removing a standby restarts the app once, so it starts under the writer lease; changing `max_loss` restarts nothing. ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)).
- The standby copy: every half of `max_loss` the standby asks the app's node for a cut, a read-only Btrfs snapshot of each managed volume, and receives it with `btrfs send` and `receive`: the whole volume first, then only what changed since the last cut both hold. Each stream is framed with its SHA-256 and length, received into a directory of its own and counted only once a durable receipt names the whole cut; the leader then records it. A stream cut short or altered leaves the previous cut as it was; a received volume is flushed to disk before its receipt, the receive is confined to its directory (`--chroot`), the standby dials the home over TLS bound to the home's certificate, neither side copies below 5% free space, and every volume sent is audited as `standby.volume_sent`. The cuts live in `<volumes>/.standby-cuts/` and `<volumes>/.standby/`, out of the snapshot schedule's reach, and each side keeps the recorded cut and the newest two after it ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)).
- Seeing a standby: `relish inspect` has a `Standby:` line (where the copy is, how old, against `max_loss`, how long a first copy has been seeding, and whether the app would fit there); `relish apps` and `status` note a copy past its window, no standby, or a slow first copy; `relish wtf` reports `standby-stale`, `standby-lost`, `standby-seeding-slow` (past `max_loss` plus an hour), `standby-new-volume`, and `volume-unprotected` for a one-replica volume app with no standby on a node that uploads no archives. The app's node writes `reliaburger_standby_copy_age_seconds` and `_ratio`, `reliaburger_standby_seeding_ratio` and `reliaburger_standby_lost`, computed as they're read, and the built-in `standby_stale`, `standby_seeding_slow` and `standby_lost` alerts fire on them. A node keeps the copies it received until the leader releases them (another node holds a recorded complete copy, or the app or its `[standby]` is gone), then deletes them after 10 minutes; a home's own snapshots go 10 minutes after it stops being the home. The council keeps an app's newest whole copy, and the node holding it, across a re-seed and a loss. An app started afresh after its home was written off (on another node or on its standby, while a standby is seeding or none is) doesn't re-seed over that copy, and the leader refuses a copy of a volume made again in place (a replaced disk or wiped volumes directory: each volume now has an identity), notes it, and stops the standby copying until `[standby]` is applied again, or a copy that leaves out a declared volume; `relish wtf` reports `standby-new-volume` and the `standby_new_volume` alert fires. The standby checks the parent copy is on disk before it asks for an increment, and runs `btrfs receive` with `LC_ALL=C` ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)).
- Failover onto a standby: when an app's node has been dead in gossip for two minutes and its writer lease unrenewed for 80 seconds by the leader's own count, with the leader's quorum just proved and the standby alive holding a whole copy, the leader starts the app on the standby's newest copy, two apps at a time, longest dead first. One council entry moves the app to the standby at a new epoch, records a `failover` move (`relish move status`) with the cut it started from and how old it was, and makes the old home the new standby, with the shared cut as its base. The new home makes the cut its live volume as a writable Btrfs snapshot before anything starts, and the app's first start there keeps every file's owner and the root's mode: the cut carries the container user the home had handed each volume to, so the new home doesn't hand the whole tree over again as it does a new volume. The old home, when it's back, is refused its lease as "failed over" (which kills the app at once), fences the app on disk, keeps its own copy aside as `<volume>.move-tombstone-m<id>-e<epoch>` until `relish volumes delete`, and is brought up to date as the standby by an incremental send against the shared cut. A write whose outcome the leader doesn't learn keeps the old home refused until a later leadership proof settles it. `relish timeline` says what each failover lost against `max_loss` (critical past it). The leader leaves to an operator an app whose copy was older than `max_loss` (plus a minute) when its home was last heard from, whose standby isn't settled or is held back, whose home is cordoned, drained or held by an OS rollout or upgrade, whose standby node can't fence it, or while a recovered council holds its grants; `relish inspect` and `relish wtf` (`failover-withheld`) say why. A copy taken before a cancelled move still counts. A failover whose new home never starts it is held for recovery after ten minutes (`failover-needs-recovery`), and no node takes a standby cut of a volume it hasn't made live. `relish volumes failover APP [--to NODE] --yes` skips only gossip's two minutes: it still waits out the old home's 80-second lease wait, says how long is left, and is refused while gossip's roster has the home alive or suspect (a home gossip has forgotten is taken as gone), unless the standby is alive and reports it can fence the app; the timeline's loss is a bound, up to the cut's age at the home's last word plus what a cut-off home could still write under its last lease; deleting an app forgets its moves, so a re-created app is never given an old failover's copy; `[app.x.standby] failover = "manual"` leaves an app to it ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)).
- The writer lease (#2114, spike F1's design in the product): a standby-protected app runs only while its home holds a lease that Bun renews every 10 s through the leader (`POST /v1/moves/writer-leases/renew`), counted for 60 s from the send on the boot clock and held in memory only. The workload owner stops the app 10 s before the lease runs out and kills it 5 s before, Bun or no Bun; a fresh Bun starts no protected app until the leader has placed it and granted its lease; the leader grants only after a leadership proof, only to the council's placement at its epoch, and remembers its grants per term, sharing that memory with the failover address ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)). The owner takes extensions only for the epoch its workload runs at, and on Linux a leased workload, container or host process, dies with its owner: a guardian the owner forks, moves into the root cgroup and replaces if it dies empties its cgroup when the owner goes ([#3269](https://github.com/reliaburger/reliaburger/issues/3269)); Bun refuses to start a leased container, by name, on a node without `cgroup.kill` (Linux 5.14, cgroup v2) or on a rootless node ([#3284](https://github.com/reliaburger/reliaburger/issues/3284)); `relish apply` refuses init containers and sidecars on an app with a standby, since the lease fences only the app's own container. Every app with `[app.x.standby]` runs under it.
- An app with a standby goes only to a node that stops it if its workload owner dies, as its writer lease needs: rootful runc, or host processes on a node where Bun runs as root on cgroup v2, so each gets a cgroup of its own (the parent-death signal alone misses a host app's children). Rootless runc gives a container no cgroup to kill, so the container would outlive its owner and write past its lease. Each node reports `writer_lease` in its capabilities; with no such node, the scheduler leaves the app unplaced and `relish wtf` and `relish inspect` say `it has a standby, and no ready node can stop it if its workload owner dies`, `relish move` to such a node refuses and says why, a node that's sent the app anyway refuses it at admission, and `relish apply` refuses to add a standby to an app already running on such a node, naming the `relish move` that fixes it ([#3284](https://github.com/reliaburger/reliaburger/issues/3284)).
- A paused VM's boot clock stops with it (measured on QEMU with KVM and HVF), so a renewal the leader refuses because the replica is failing over, or has, now revokes the lease at once, and the owner kills the app: a home thawed after a failover writes until its next renewal, not until its lease runs out. Any other refusal leaves the replica to the reconciler's graceful stop ([#3251](https://github.com/reliaburger/reliaburger/issues/3251)).
- A council rebuilt by `relish council recover`, from a backup or with `--force`, grants no writer lease until its leader has led for one lease plus the margin (80 s), since it can't know what the lost council granted: the node that council failed an app over to may still be running it while the restored state puts it back on its old home. Renewals meanwhile get a `recovery_hold` refusal that says how long is left and doesn't revoke, so apps with a standby stop when their leases run out and start again after the hold. A new leader holds again until one has served the whole hold, which it records in council state. So every council recovery stops every app with a standby for about 80 s plus the time it takes to start again, even when nothing failed over. Stop the old voters before `recover --force`: an old majority that's only partitioned can still renew the node it promoted ([#3285](https://github.com/reliaburger/reliaburger/issues/3285)).
- Writer-lease renewals and answers carry the council's recovery epoch, so a node that can reach both an old council an operator replaced with `relish council recover --force` and the recovered one takes its leases from the recovered one only. Bun ignores every answer from a council older than one it has heard from, the workload owner refuses an extension from one older than any it has taken, and the old leader refuses a renewal that names a newer epoch with an `older_council` refusal that says the council was replaced. The old council's lease isn't revoked; nobody extends it, so it runs out. A node that only ever reaches the old council still runs under it, so stop the old voters, or cut them off from the workers, before `recover --force` ([#3294](https://github.com/reliaburger/reliaburger/issues/3294)).
- Bun keeps the newest council recovery epoch it has heard in `writer-lease/recovery-epoch.json` in its data directory, written before it acts on a newer one and scoped to the kernel boot, so a restarted Bun still refuses an old council's writer-lease grants; a reboot starts clean, like the leases. If the file can't be read, Bun asks for no writer lease until it can. `WriterRenewRequest.recovery_epoch` is now required ([#3313](https://github.com/reliaburger/reliaburger/issues/3313)).
- Volume archive manifests are schema 2: the cluster that sealed the archive, the release that wrote it, the volume's backend, size and container user, and the file properties the archive keeps and drops, authenticated with a key derived from the master key and bound to the archive's sealed header. A reader refuses an unreadable manifest, one that doesn't match its place or its archive (`manifest_mismatch`), an archive from another cluster, a missing, truncated or corrupted archive, and one sealed under another master key, each with its own reason. `relish snapshot list --from` marks every string it read from the bucket as untrusted in JSON and strips terminal escapes from its table ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- `relish snapshot list APP --from URL` lists the volume archives an object store holds for an app, from every node, newest first, reading only their manifests: no master key or running cluster needed ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- `relish snapshot restore APP --from URL [--archive KEY]... [--to NODE] [--node-is-off NODE]` restores an app's volumes from the archives in an object store onto any node, as a cold move whose source is the archive: the target checks each archive's header, its manifest's authentication and that it fits before downloading, unpacks it into private staging with the volume's size applied, and activation switches it in and makes the target the app's home. A stopped app stays stopped until you apply it again; a running one keeps running on the target. It works onto Btrfs, loop-ext4 and plain-directory volumes, picks a node the app fits on without `--to` and the newest snapshot covering every volume without `--archive`, refuses while the app runs on a live node, and needs `--node-is-off` naming the home whenever gossip can't see it, since a cut-off node may still run the app. `relish move status` and the timeline show it, and a failed restore keeps the archive reader's code (`corrupted`, `wrong_key`, `no_space`, ...) under `restore.failure`. Its progress counts files as well as bytes, and a restore whose copy starts again a sixth time is cancelled with a reason that names the store ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- A restore of an app with a standby that goes on without its home's fence (`--node-is-off`) waits, before it activates, until the leader has granted the home's writer lease nothing for the lease and its margin (80 s, from the home's last renewal or the leader's takeover), and refuses the home's renewals from that check on, as a failover does: a home that's cut off rather than powered off keeps its lease for up to a minute and runs the app until it runs out. `relish move status` shows how long is left and the timeline records the wait (`restore.writer_lease_until_unix_ms`); a home that keeps renewing gets the restore cancelled after ten minutes, saying it isn't off. A restore onto the app's own standby seeds the old home as the new standby in full, not from the last common cut ([#2114](https://github.com/reliaburger/reliaburger/issues/2114), [#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- `relish council recovery-identity --root-backup FILE --node-id NAME --out FILE` signs a recovery identity offline, on the operator's machine, with the root CA backup and its passphrase or age identity, and `relish council recover --recovery-identity FILE [--identity-dir DIR]` exchanges it for a node identity from the restored Node CA. A cluster that lost every machine can now start again on new machines without a kept node identity. The recovery identity is a certificate with no private key and a private extended key usage, so nothing can use it for TLS; it lasts an hour by default (`--ttl`, 1m to 7d), judged by the recovering machine's clock. Recovery refuses one another cluster's root signed, an expired one, one the restored state already records as used, and a decommissioned name; it revokes the recovery identity and any older certificate of the same name in the recovered council, and records the use in that node's audit log and timeline as `council.recovery-identity-used` (the audit record stays on that node; the revocation is what the council replicates). These checks are a record of the operator's consent, not a lock: whoever holds a council backup and the master key can issue node certificates without one, and a council restored from a backup older than the use would take the same file again until it expires. The council now refuses to hand out a certificate serial at or above 2^62, the range recovery identities use. The clean-machine drill now keeps no node identity ([#3308](https://github.com/reliaburger/reliaburger/issues/3308)).
- `relish snapshot rehearse APP --from URL [--archive KEY]... [--validate CMD...]` rehearses a recovery: the council writes a scratch copy of the app into a test lease's own `rbtest-*` namespace and admits no other spec for it; its node fills the copy's volumes from the app's newest archives (or the ones named); the copy runs with no ingress, none of the app's secrets, no `pre_stop` hook, runtime knobs or metrics, and its egress denied, which also keeps it out of every other namespace (`--allow-egress` keeps the app's own, and on a node without eBPF then nothing keeps the copy from the cluster's live apps); relish runs the check inside it, releases the lease and reports the recovery point, how long the restore, start, check and cleanup took, and the outcome by code (the archive reader's, or `unschedulable`, `start_failed`, `start_timeout`, `validation_failed`, `validation_error`, `cancelled`, `cleanup_unconfirmed`, `abandoned`). A rehearsal whose copy isn't confirmed gone never passes, an app is rehearsed once at a time, host-process apps (`exec`, `script`) are refused, the record keeps only the `--validate` command's program and a digest of its command line, and the app itself is never touched. `relish snapshot rehearsals` lists the last five of each app, `relish inspect` shows the last one, `relish wtf` warns with `rehearsal-failed`, and the timeline gains `rehearsal` events; `POST /v1/rehearsals`, `POST /v1/rehearsals/{id}/finish` and `GET /v1/rehearsals` are the API ([#632](https://github.com/reliaburger/reliaburger/issues/632)).
- `relish inspect APP` says what losing each node the app runs on would do: whether it keeps serving, whether the survivors take its replacements (or why not), whether its volume is only on that node, and whether the council keeps its majority. The leader works it out by running its own placement pass with the node gone; asking moves nothing. `GET /v1/resilience` returns it for every app ([#631](https://github.com/reliaburger/reliaburger/issues/631)).
- Two resilience goals under `[app.NAME.placement]`: `survive_node_loss = true` and `spread_across = "LABEL"`. `relish wtf` checks them in a new `resilience` check and reports a goal the cluster can't meet as `resilience-goal-unmet`; a node without the label makes a spread goal unknown. Declaring a goal restarts nothing, `relish rollback` keeps today's goals, and the scheduler doesn't place by it ([#631](https://github.com/reliaburger/reliaburger/issues/631)).
- The node-loss assessment knows standby copies: losing the home of an app with `[standby]` says its standby starts it at least about two minutes later (gossip's dead verdict and the leader's failover wait, two apps at a time, plus the app's start), losing up to its `max_loss`, when the leader's own failover rules would fail it over (a whole copy within the window, not `failover = "manual"`, not held back, a home not cordoned, draining or held by an OS rollout or upgrade, a live standby that can fence the writer, and a council majority, whose voters are known). Otherwise it says the app waits for its home and names every reason, with the `relish volumes failover` that would start it by hand. `relish wtf`'s `resilience` row names such apps apart, and the JSON gains `fails_over`, `no_failover`, `by_hand` and `standby_copy` ([#3305](https://github.com/reliaburger/reliaburger/issues/3305)).
- An app with a replica on a node gossip has already reaped is unknown on its own in the resilience assessment, naming the node (`unknown` on its entry in `GET /v1/resilience` and `relish inspect -o json`); the other apps keep their answers. An app with a standby whose home was reaped is unknown the same way, with no failover promised. Stale evidence from a member still makes the whole assessment unknown ([#3258](https://github.com/reliaburger/reliaburger/issues/3258)).
- `relish drain status -o json` and `GET /v1/nodes/{node}/drain` gain `waiting`: the replicas the drain would move that no other node can take, each with its `app`, `ordinal`, the scheduler's `reason` and, when labels are the reason, the app's `required` labels ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).
- `relish wtf` reports a drain with a waiting replica as the `drain-waiting` finding, and the timeline records it once per wait as the `placement.drain_waiting` decision ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).
- Each OS rollout's record keeps its steps (`steps` in `GET /v1/os/rollout`, its newest 512): the start, each node's drain, update, reboot and return, and any pause, resume, abort or completion, each with its time, node and message ([#3212](https://github.com/reliaburger/reliaburger/issues/3212)).
- The release gate rehearses a clean-machine restore: `scripts/release/qualify-clean-restore.sh` builds a three-node quickstart cluster with council backups and volume archives in an S3 bucket on the Mac, writes known data into a PostgreSQL, a Redis and a tree of files, destroys every VM, and rebuilds on new VMs from the backups, the archives and the bootstrap directory alone: `relish council recover --from`, join tokens, `relish snapshot list --from` and `relish snapshot restore --node-is-off`, then checks the data byte for byte and records each step's time and what was lost. The manual's operations chapter walks through the same steps under "Restoring onto a clean machine" ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- The release gate breaks a failover on purpose: `scripts/release/qualify-failover-recovery.sh`, the `failover-recovery` profile, builds a three-node quickstart cluster with two nodes on Btrfs volumes and a standby-protected app that writes a ledger line a second, then runs twelve scenarios: the home powered off, Bun killed on the standby, on the leader, on the new home and on the old home at each step of a failover, a leader change just before the decision, the home back before `failover_after` and back the moment the failover commits, the zombie home cut off with its Bun running and with its Bun hung, and a home whose Bun freezes with a lease renewal in flight and thaws after the failover (spike F1's m3). From the app's ledger, read on both labelled nodes, it checks that no two writers' runs overlapped, that nothing reached a copy set aside after the failover was decided, that a zombie stopped writing within its lease, that the loss stayed within `max_loss`, that the app ended up on exactly one node and that the old home became the standby again. It runs once on a Mac and once on a Linux host, a record each ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)).
- The release gate's soak gains four lanes for "When a node dies", on probation in their first gate: `standby` (the copy's age against `max_loss`, and `standby_stale` firing and clearing when the standby is cut off), `failover` (power off a standby-protected app's home; it serves from the standby within 300 s, loses no more than its window by its own write ledger, never has two writers, and the old home becomes the standby), `rehearsal` (`relish snapshot rehearse` of a volume app from S3 every fourth cycle) and `resilience` (the assessment taken before each node loss against what the loss did). Each is dropped at setup, with the reason, on a candidate without its feature ([#2114](https://github.com/reliaburger/reliaburger/issues/2114), [#632](https://github.com/reliaburger/reliaburger/issues/632), [#631](https://github.com/reliaburger/reliaburger/issues/631)).
- The hardware lane has a run sheet for 0.4.2's exit test (#2114), `image/lab/hardware/exit-test-0.4.2.md`: a power cut to the home of a PostgreSQL with a standby, the failover, the old home's return, a running home cut off from the cluster, and a restore and a rehearsal from an archive. It was rehearsed twice on the QEMU lab, which corrected it, and passed on the three Wyse 3040s on 30 December 2026: serving again 159 s after the power cut, 76 rows (about 135 s) lost against a `max_loss` of 5 minutes, and a cut-off home stopped 43 s after its cable came out ([the record](docs/qualification/2026-12-30-v0.4.2-exit-test.md)).

### Changed

- `relish snapshot create` and the snapshot schedule, on a volume that isn't on Btrfs, now say what to do instead: put `[storage] volumes` on Btrfs, or dump the app's data to the object store from a cron job; a restore works on any backend ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- Managed volumes are mounted into containers `nosuid,nodev`, under runc and rootless runc. A set-uid binary in a volume (written by the app, restored from an archive or carried by a move) runs as the user who starts it, and a device node in one can't be opened. Keep set-uid helpers in the image and ask for devices with the `devices` runtime knob ([#3274](https://github.com/reliaburger/reliaburger/issues/3274)).
- Host-path volumes are mounted into containers `nosuid,nodev` too, under runc and rootless runc: a set-uid binary or a device node in an allowlisted host directory gives the app nothing. A host-path volume whose directory really holds devices says `holds_devices = true` to keep both working; `relish apply` refuses `holds_devices` on a managed volume. A host-path `config_file` is mounted `ro,nosuid,nodev`, with no opt-out ([#3336](https://github.com/reliaburger/reliaburger/issues/3336)).
- `relish move status` says how far a cold move's volumes are while the source hashes them and while the target copies them: the stage, the bytes and entries, and how long ago they last grew, instead of "waiting for activation". `relish drain status` adds the same to a cold move's line, and `GET /v1/moves` has it as each record's `transfer` ([#3178](https://github.com/reliaburger/reliaburger/issues/3178)).
- Volume archives keep hardlinks as links and a volume root's owner and mode, and leave out sockets, FIFOs and device nodes instead of failing the export on a socket. Extended attributes and ACLs are still not kept; each manifest says so ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)).
- Bun logs a Raft log append that takes a second or more, `raft: appending 1 log entry took 12345 ms`, so a council write that times out with "outcome unknown" shows whether a slow fsync held it ([#3296](https://github.com/reliaburger/reliaburger/issues/3296)).
- The timeline's drain start counts the replicas it found as `N replicas to move or wait`: it's written before the scheduler has said which of them no other node can take, and the `placement.drain_waiting` decision after it names those ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).

### Fixed

- An app failed over onto the same node a second time (a → b, b → a, a → b) now starts there. The node heard of the first failover again, failed to make its long-gone copy live, left the app out of that pass, and made the third failover's copy live with no size, so every deploy refused it ("volume /data already exists with size none") until the failover was held for recovery. A target now hears only of the replica's latest move that wasn't cancelled, and a failover's copy waits for a pass that carries the app's spec. The `failover-recovery` profile found it ([#3341](https://github.com/reliaburger/reliaburger/issues/3341)).
- A replica that comes back to a node no longer has its live copy set aside as an older move's tombstone. A source kept acting on every move away that had ended, so once that move's tombstone was gone (expired after a day for a cold move, or removed by an operator), a later move back had its freshly switched-in copy renamed aside, aged and deleted, while the app kept writing into it and would restart on an empty volume. This affects cold moves since 0.4.1. The council no longer tells a source of a move away once a later move (not a cancelled one) has brought the replica back to it, and the node skips such a move itself too; a source whose replica moved on elsewhere still hears of the move, so a failover's returning old home still fences the replica and a cold move's source still sets its old copy aside ([#3345](https://github.com/reliaburger/reliaburger/issues/3345)).
- `relish exec` into an app with a standby works: every command answered `exec command was interrupted`, because the exec helper's record copied the workload's writer-lease flag and its owner refused it for want of a lease. An exec now lives and dies with its leased workload: the workload's lease and guardian end its command too. A helper its owner refuses now says why (`exec command never started: ...`) ([#3347](https://github.com/reliaburger/reliaburger/issues/3347)).
- After a failover, `relish snapshot restore APP --from URL` and `relish snapshot rehearse APP --from URL` work without `--archive` again. The snapshot schedule snapshotted and uploaded each tombstone a failover or a move kept aside (`<volume>.move-tombstone-<id>-e<epoch>`) every interval as if it were one of the app's volumes, and the restore then wanted an archive of every volume the store held, tombstones included. The schedule and `relish snapshot create` now take only the app's own volumes, never a copy a move kept aside (tombstones, `.move-orphan-` and `.move-displaced-` copies), and refuse one named with `--volume`; restore and rehearse pick one archive per volume the app's spec declares and ignore archives of any other volume, so a store that already holds tombstone archives restores too. A failed `relish snapshot restore --from` now says `snapshot restore failed:`, and `relish snapshot list --from` says `snapshot list failed:`, instead of `council recover failed:`; restoring an app that isn't applied says to apply it first. `relish apply` refuses a managed volume whose mount path is named like a kept-aside copy, since nothing would back it up ([#3350](https://github.com/reliaburger/reliaburger/issues/3350)).
- `relish volumes` says what set each tombstone aside. A failover's is kept until you remove it with `relish volumes delete`, since it may hold the writes the failover lost; before, every tombstone was explained as a cold move's, removed a day after the move. The node's tombstone ledger notes a failover's, and `GET /v1/volumes` marks each tombstone `move` or `failover` ([#3353](https://github.com/reliaburger/reliaburger/issues/3353)).
- A home cut off from the leader whose writer lease ran out no longer tries to start its app again and again: each start the lease refused counted as a restart, so after a failover `relish wtf` called the healthy app a crash loop and advised a rollback. The node now waits, stopped, with no restart counted, and starts the app as soon as a leader grants the lease; it records the wait once, as a `stop` event with the decision `restart.awaits_writer_lease` ([#3351](https://github.com/reliaburger/reliaburger/issues/3351)).
- When a cut-off home's writer lease runs out, Bun's journal says so then (`writer lease on default__db-0 runs out in 10 s and no leader has renewed it, so its owner stops it now`), with a `stop` event on the timeline, instead of staying silent until the link returns. A revoke or extension that reaches a container before its start, or after its workload has exited, no longer logs `the runtime role has no bound command`: the runtime reports that nothing runs under the lease, and Bun stays quiet. A leased container reads Bun's lease book again once its launcher runs, so a failover's revoke that landed during its start stops it at once instead of when its old lease runs out ([#3352](https://github.com/reliaburger/reliaburger/issues/3352)).
- A volume a cold move carried keeps its files' owners and its root's mode through its first start on the target. The move copied them, but the target's record didn't say which container user the volume had been handed to, so the first start handed the whole tree to the container user again and set the root to 0755: a PostgreSQL data directory lost its service user and its 0700. The source's manifest now carries the container user its record names, under the digest, and the target records it at the switch, as a restore already did ([#3329](https://github.com/reliaburger/reliaburger/issues/3329)).
- A restore, or a move, involving a node gossip had called dead long before no longer waits another 30 seconds in `requested`: the leader times a node's death from when gossip first called it dead (or, for a node gossip no longer lists, from when that Bun last saw it alive), not from when a move first named it. A node the leader's Bun never saw alive, as after a council recovery, counts as dead from when that Bun started. The clean-machine drill's restores onto fresh nodes took 30 s to leave `requested`; they now take about 2 s. A restore requested within 30 s of the home's death still waits out the rest ([#3310](https://github.com/reliaburger/reliaburger/issues/3310)).
- A cold move's target takes the volume only from the node the leader named as its source: it checks that the server's certificate carries that node's id, not just that the cluster CA signed it. Before, another node of the cluster answering at the source's address could have fed the target a volume ([#3273](https://github.com/reliaburger/reliaburger/issues/3273)).
- A cold move's or a failover's target never makes the moved volume empty once the move is past activation and the copy isn't on its disk. Before, only the placement poll's order held the app back, so if the order stopped being listed (a resolved move, a record past the council's window, a missed poll) the node could make an empty volume and start the app on it. The target now writes `<volume>.move-owed.json` beside the volume, naming the move, until the copy is switched in, and Bun refuses to create that volume meanwhile with an error naming the move. A staged copy with its complete receipt waits for its switch the same way, whether or not a poll lists its move. `relish volumes` lists an owed volume as `owed a moved copy` and `relish wtf` reports it as `volume-owed-copy`. To accept an empty start instead, once the council no longer lists the move, stop the app and `relish volumes delete` the volume on that node ([#3320](https://github.com/reliaburger/reliaburger/issues/3320)).
- A drain no longer lists a replica that no other node can take as moving until its deadline. `relish drain` and `relish drain status` list it as waiting with the scheduler's reason, the replica keeps running, and it moves once another node can take it; `relish uncordon NODE` cancels the drain. An OS rollout doesn't reboot a node while such a replica waits ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).
- A node that has just started or joined a cluster no longer answers 404 through its ingress for a host whose routes haven't reached it yet. Until the cluster's first routes arrive, a host it has no route for gets 503 with `Retry-After: 1`, so a client retries or tries another node instead of hearing that the app doesn't exist ([#3213](https://github.com/reliaburger/reliaburger/issues/3213)).
- `relish timeline` keeps an OS rollout's story after the reboots it causes. Each node's drain, update, reboot and return, and the rollout's start, pauses and end, are read from the rollout's record in the council (source `os`, kind `os_rollout`), so the leader's own reboot at the end no longer takes them with it. The drain's finer lines are still events in the leader's memory ([#3212](https://github.com/reliaburger/reliaburger/issues/3212)).
- `relish drain NODE --force` on a node you're already draining, or any second `relish drain` of it, no longer adds a second "cordoned by a drain" line to the timeline. The node's cordon keeps the time the drain first set it, in `relish nodes` and `relish wtf` ([#3206](https://github.com/reliaburger/reliaburger/issues/3206)).
- `relish wtf` names the move when an app runs short because a cold move is carrying its replica: `app mv-sized/default runs 0 of 1 replicas: move m2 is copying its volume to node-3 (`relish move status m2`)`, so a planned move doesn't read as an outage ([#3214](https://github.com/reliaburger/reliaburger/issues/3214)).
- A followed event stream (`GET /v1/events?follow=true`, and the dashboard's live events) no longer goes deaf to a node that lost power or froze without closing its connection. Each node's feed into the stream now ends after 45 seconds with nothing on it, not even the keep-alive every node sends every 15 seconds, and is opened again. The writing-a-controller chapter of the manual documents the keep-alive, so your controller can do the same ([#3220](https://github.com/reliaburger/reliaburger/issues/3220)).
- `relish tui`'s events and logs views no longer show a live stream that carries nothing when the node they follow lost power or froze without closing the connection. They ping the node every 15 seconds, and after 45 seconds with nothing back they show the stream down and open a new one ([#3220](https://github.com/reliaburger/reliaburger/issues/3220)).
- An app instance leaving a node in a `relish drain`, a `relish stop` or a reschedule keeps running until every other node has stopped routing to it, for up to five seconds, as a rolling deploy's old instance already did. A WebSocket another node's ingress had open to it now gets its Close 1001 before the instance stops, instead of a bare disconnect, and that node's next request no longer goes to the stopped instance and gets a 502 ([#3221](https://github.com/reliaburger/reliaburger/issues/3221)).
- A cold move whose copy fails and starts again is no longer cancelled as stalled while the retry copies: the leader takes the retry as a new attempt counted from zero, where it used to see no growth until the retry passed the failed attempt's count. The same holds for a source that hashes again after a failure or a Bun restart. `relish move status` says which attempt it is, and a move whose transfer starts again more than four times (five attempts) is cancelled ([#3175](https://github.com/reliaburger/reliaburger/issues/3175)).
- A cold move of a volume with many empty or tiny files (a maildir, a `node_modules` tree) is no longer cancelled as stalled or under the floor while its target copies: the target reports the files, directories and links it has made as well as the bytes, and each counts for a second's worth of the floor, as when the source hashes ([#3176](https://github.com/reliaburger/reliaburger/issues/3176)).
- `relish nodes`, `relish status` and `relish wtf` show a node as cordoned while it has no fresh state report, as when an OS rollout's node is back from its reboot but hasn't reported yet. `GET /v1/cluster/capacity` gains `not_reporting_cordons` with those nodes' marks. The scheduler kept work off such a node all along; only the label was missing ([#3215](https://github.com/reliaburger/reliaburger/issues/3215)).
- After a council recovery, a managed-volume app no longer starts on a new, empty volume on a home that came back under its old name on an empty disk, as the first machine of a clean-machine restore does when it takes node 1's name. Recovery holds every volume app's homes: a home that kept its volume runs the app as before, and one that didn't leaves it unstarted, which `relish wtf` (`volume-held-after-recovery`) and `relish inspect` (`Held:`) report with both ways out. `relish stop` lifts the hold: restore with `relish snapshot restore --from` and apply the app to bring its data back, or apply it straight away to start it empty. The leader ends a hold by itself once the node runs the app, or once a restore, move or failover takes the app to another node ([#3309](https://github.com/reliaburger/reliaburger/issues/3309)).
- A rollout no longer fails with `cannot restore workload ownership: ... record replaced too often while reading` on a node that is also running jobs. Reading the node's launches gave up after a job executor replaced its route record eight times during one read; it now keeps reading for up to two seconds, and a failed read of the node's launches is asked again for up to five seconds before the rollout gives up ([#3270](https://github.com/reliaburger/reliaburger/issues/3270)).
- A stop of an instance that has already stopped no longer runs its `pre_stop` command again. A retried retirement, and the node's shutdown before an OS rollout's reboot, logged `pre_stop could not run: ... runtime exec admission is sealed` for the drain's last replica ([#3216](https://github.com/reliaburger/reliaburger/issues/3216)).
- `relish apps` no longer calls an app unschedulable while its replicas run on a draining node and only their replacements can't be placed. It says `waits on a drain: its replacements can't be placed (0 of 2)` with the scheduler's reason and the app's required labels; an app with no replica running is still unschedulable ([#3238](https://github.com/reliaburger/reliaburger/issues/3238)).
- `relish os resume --skip-drain NODE` skips the drain that stalled and no later one. A node whose update then failed, retried with a plain `relish os resume`, used to skip its next drain too and reboot with what still ran on it ([#3197](https://github.com/reliaburger/reliaburger/issues/3197)).
- The QEMU lab and the image tests' Mac path start on Homebrew's QEMU 11, which ships the aarch64 UEFI variables template as `edk2-aarch64-vars.fd`; `rbnode.sh`, `server-up.sh`, `watchdog-check.sh` and `hung-check.sh` copied `edk2-arm-vars.fd` and stopped there. They take whichever exists.
- The soak's check for your own controllers no longer fails a leader kill for a stream drop that a later fault caused, or counts each kill twice. The stream itself reopened within 7.1 seconds every time ([#3220](https://github.com/reliaburger/reliaburger/issues/3220)).

### Known issues

- A home cut off from the cluster (not powered off) keeps taking scheduled snapshots of its volumes after the app fails over, and uploads them once it's back, so for a while the newest archive in the store can be the old home's stale copy. `relish snapshot restore` and `relish snapshot rehearse` without `--archive` take the newest archive: shortly after a failover, name the new home's archive with `--archive` (`relish snapshot list APP --from URL` shows each archive's node and time), or wait for the new home's next snapshot. The exit test on the Wyses saw the stale archives in the listing but never as the newest. Fixed in 0.4.3 ([#3367](https://github.com/reliaburger/reliaburger/issues/3367)).
- Two of Bun's journal lines about a cut-off home's writer lease end with a literal issue number, `(#3352)` and `(#3351)` ([#3362](https://github.com/reliaburger/reliaburger/issues/3362)).
- Seconds after taking over, a new leader can log that an app won't fail over by itself and advise `relish volumes failover`, then fail it over by itself as it should: it hadn't yet heard the standby node's capabilities ([#3363](https://github.com/reliaburger/reliaburger/issues/3363)).
- `relish wtf` can report `standby_stale` for some minutes after a failover while `relish inspect` shows a fresh copy; it clears by itself ([#3364](https://github.com/reliaburger/reliaburger/issues/3364)).
- `relish wtf` can keep a `cpu-throttling` finding for an app after it's deleted ([#3369](https://github.com/reliaburger/reliaburger/issues/3369)).
- A placement poll that briefly leaves out a standby-protected app's replica can kill the replica's start under its writer lease; the next poll starts it again, with one restart counted ([#3359](https://github.com/reliaburger/reliaburger/issues/3359)).

## [0.4.1] - 2026-12-25

Planned maintenance: cordon, drain and uncordon a node, move an app and its volume to another node, OS rollouts that drain before they reboot, and one availability budget per app that rollouts, drains and moves all spend. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.1), [release log](docs/release-log.md#041-planned-maintenance).

### Upgrading

- 0.4.1 moves the wire protocol from 64 to 65 and the state format from 80 to 81 (65/81), once for the whole release, so a 0.4.0 cluster can't roll onto it in place: nodes refuse 64/80 peers and data directories, and a 0.4.0 leader refuses `relish upgrade start v0.4.1`. Export the old cluster's configuration with `relish cluster export`, start a fresh cluster and import it, after the checks in [upgrading from 0.4.0](docs/releasing.md#upgrading-from-040). A cluster on a `release-0-4-1` nightly needs a fresh cluster too.
- Appliances: reinstall machines on the 0.4.1 OS image with `relish netboot` and `relish machines claim`. 0.4.0's `relish os upgrade` refuses an image with other cluster formats. `--wipe` no longer covers a disk that holds a node's data without a yes at the terminal ([#3023](https://github.com/reliaburger/reliaburger/issues/3023)).
- `[deploy] max_surge` and `max_unavailable` now count across the whole app, not per node, and drains and cold moves spend the same `max_unavailable`. With the defaults (1 and 0) rollouts behave as before; with larger numbers several nodes roll at once ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)).
- OS rollouts take longer and can pause: each node drains before its reboot, and a drain unfinished after 30 minutes pauses the rollout. `relish os resume --skip-drain NODE` reboots that node anyway ([#661](https://github.com/reliaburger/reliaburger/issues/661)).
- A Bun upgrade no longer drains: its cordon keeps new work off the node and leaves running work alone. Run `relish drain` first if you want the node empty.
- `relish history -o json` prints an object (`history`, `rollouts`, `in_flight`, `waiting_on`) where 0.4.0 printed a list, and `GET /v1/deploys/history` carries the same ([#3077](https://github.com/reliaburger/reliaburger/issues/3077), [#3082](https://github.com/reliaburger/reliaburger/issues/3082)).
- Moving a volume needs node certificates; `[security] allow_insecure_volume_transfer = true` on every node lifts that for development only. A move carries file contents and modes, not setuid or setgid bits, extended attributes, ACLs or modification times ([#657](https://github.com/reliaburger/reliaburger/issues/657)).
- If a node's firewall perimeter never loads, a launch that publishes a port inside `port_range` fails after 30 seconds, where 0.4.0 ran it with a warning ([#2537](https://github.com/reliaburger/reliaburger/issues/2537)).
- Servers you set up yourself: set `vm.compact_unevictable_allowed=0`; Bun warns at start when it's 1 ([#3012](https://github.com/reliaburger/reliaburger/issues/3012)).

### Added

- `relish cordon NODE`, `relish drain NODE` and `relish uncordon NODE`. A cordoned node gets no new work; a drain starts each restartable replica's replacement elsewhere before it stops the old one, requeues replayable job chunks, lists what can't move with the reason, and leaves the node cordoned. `--force` stops what's blocked and says so; a timeout tears nothing down; a new leader carries a drain on. `relish drain status` shows it, and cordons and drains name who set them ([#656](https://github.com/reliaburger/reliaburger/issues/656), [#2106](https://github.com/reliaburger/reliaburger/issues/2106), [#3098](https://github.com/reliaburger/reliaburger/issues/3098)).
- `relish move NAMESPACE/APP --to NODE` moves a replica to another node, with `move status`, `move cancel` and `move resolve`. A move record in the council, an ownership epoch per replica and a fence on each node keep the replica on at most one node. Managed volumes (plain directory, loop-ext4, Btrfs) travel with it, each file checked by SHA-256, and the source keeps its copy as a tombstone for a day ([#657](https://github.com/reliaburger/reliaburger/issues/657)).
- `relish drain --move-volumes` moves apps with a managed volume cold instead of leaving them to block the drain. Off by default ([#657](https://github.com/reliaburger/reliaburger/issues/657)).
- A cold move's copy slower than 64 KiB a second, or a source hashing slower than 64 KiB or one file a second, is cancelled before activation and the source runs the replica again ([#3138](https://github.com/reliaburger/reliaburger/issues/3138)).
- OS rollouts drain each node before its reboot and reboot it once nothing that moves is left; the scheduler prefers nodes already on the new OS while a rollout runs. `relish drain status -o json` says whose drain it is, and `relish drain status`, `relish wtf` and the timeline read a rollout's drain as the rollout's ([#661](https://github.com/reliaburger/reliaburger/issues/661)).
- `relish wtf` shows each cordon and drain, warns about a drain that's blocked, timed out or holding forced stops, and follows a drain's cold moves. `relish timeline` and `GET /v1/events` have `cordon`, `drain` and `move` event kinds, and the scheduler's drain decisions are rules ([#656](https://github.com/reliaburger/reliaburger/issues/656), [#659](https://github.com/reliaburger/reliaburger/issues/659)).
- `relish volumes` lists every managed volume on every node, and `relish volumes delete APP PATH` removes one after asking. `relish wtf` warns about a volume no app claims ([#2121](https://github.com/reliaburger/reliaburger/issues/2121)).
- An agent token can carry a fault grant (`relish token create --agent --faults`): one namespace, workload faults only, 5 to 15 minutes each, only while the agent holds a live lease. `relish agent fault inject` and `clear`, and `relish mcp --chaos`, use it ([#2845](https://github.com/reliaburger/reliaburger/issues/2845), [#2846](https://github.com/reliaburger/reliaburger/issues/2846)).
- Sidecars get their app's egress allowlist from the moment they start, keep the network until they've exited, and take their own `stop_signal`, `stop_grace`, `pre_stop` and health check. A sidecar that's down makes `relish status` read DEGRADED ([#1315](https://github.com/reliaburger/reliaburger/issues/1315), [#3089](https://github.com/reliaburger/reliaburger/issues/3089)).
- `relish lint` and `apply` warn when a health check that can restart an app looks like a dependency check ([#2971](https://github.com/reliaburger/reliaburger/issues/2971)).
- `bun retire` removes a stopped node's pinned eBPF hooks, `bun cleanup --orphans` removes the ones a deleted data directory left behind, and `relish setup --ssh --remove` runs it ([#3033](https://github.com/reliaburger/reliaburger/issues/3033), [#3055](https://github.com/reliaburger/reliaburger/issues/3055)).
- An orphaned host workload that Bun kills at start, or refuses to, is an `orphaned-workload` event, and a refusal is a critical `relish wtf` finding ([#3102](https://github.com/reliaburger/reliaburger/issues/3102)).

### Changed

- The leader runs every rollout within one budget for the whole app, held in the council; a newer spec carries the steps in flight over, and the council keeps a summary of each ended rollout instead of every step ([#1776](https://github.com/reliaburger/reliaburger/issues/1776), [#3077](https://github.com/reliaburger/reliaburger/issues/3077), [#3081](https://github.com/reliaburger/reliaburger/issues/3081)).
- One cordon record per node, in the council, replaces the three ways a node used to be cordoned (upgrade, OS rollout, node-drain fault) ([#2106](https://github.com/reliaburger/reliaburger/issues/2106)).
- The audit log records a call a follower forwards to the leader once, on the leader, with `forwarded_from` and `forwarded_to` ([#3143](https://github.com/reliaburger/reliaburger/issues/3143)).
- The firewall perimeter drops only the host ports Reliaburger has published inside `port_range`, not the whole range ([#2537](https://github.com/reliaburger/reliaburger/issues/2537)).
- A short runc job makes no full Btrfs commit where it made 13, and container network setup runs 7 owned commands instead of 21 ([#2628](https://github.com/reliaburger/reliaburger/issues/2628), [#925](https://github.com/reliaburger/reliaburger/issues/925)).
- The appliance has no spare consoles, masks Ctrl-Alt-Del, limits SysRq to the recovery keys and logs its network link at every boot ([#2279](https://github.com/reliaburger/reliaburger/issues/2279)).
- A retried first deploy replaces replicas that never became ready in place, instead of needing room for two ([#2951](https://github.com/reliaburger/reliaburger/issues/2951)).

### Fixed

- Restarting Bun on a rootful cgroup v2 node with eBPF no longer kills its host `exec` and `script` apps and exits once: the process runtime reports a host app's own cgroup, so the restarted Bun adopts it ([#3202](https://github.com/reliaburger/reliaburger/issues/3202)).
- Bun's locked code stays in memory: the appliance and the quickstart guest set `vm.compact_unevictable_allowed=0` and Bun's code is aligned to 2 MiB, after 0.4.0's known agent-loop stall ([#3012](https://github.com/reliaburger/reliaburger/issues/3012)).
- `relish scale`, and `relish set env` with no real change, no longer roll every running replica of an app whose file named no namespace ([#3114](https://github.com/reliaburger/reliaburger/issues/3114)).
- `relish netboot --wipe` asks before wiping a disk that holds a node's data, and a declined node boots its own disk ([#3023](https://github.com/reliaburger/reliaburger/issues/3023)).
- A machine added with `relish machines claim` (no `--create`) or `relish image seed` gets the cluster's operator key, so it takes Bun upgrades ([#3101](https://github.com/reliaburger/reliaburger/issues/3101)).
- Ingress: a backend that answers before the request body has finished reaches the client instead of a 502, and its connection doesn't go back to the keep-alive pool ([#2980](https://github.com/reliaburger/reliaburger/issues/2980), [#3053](https://github.com/reliaburger/reliaburger/issues/3053)).
- The fault list and the cluster summary honour a token's `[permission]` app list ([#2986](https://github.com/reliaburger/reliaburger/issues/2986), [#3019](https://github.com/reliaburger/reliaburger/issues/3019)).
- A host workload whose owner died no longer makes Bun crash-loop at start: Bun stops it through its own cgroup leaf and starts it again ([#3070](https://github.com/reliaburger/reliaburger/issues/3070), [#3086](https://github.com/reliaburger/reliaburger/issues/3086)).
- The process runtime releases the service a failed scale-up leaves empty, and counts a stop of an instance it never started as stopped ([#3162](https://github.com/reliaburger/reliaburger/issues/3162)).
- `relish logs-search` reads `s3://` and `gs://` archives ([#3069](https://github.com/reliaburger/reliaburger/issues/3069)).
- `relish timeline` keeps the order a node recorded its events in within one second ([#3170](https://github.com/reliaburger/reliaburger/issues/3170)).
- `relish wtf` no longer calls crash-loop evidence unknown when a node's event ring is full, and names an API listener that misses the node's advertise address ([#3004](https://github.com/reliaburger/reliaburger/issues/3004), [#3032](https://github.com/reliaburger/reliaburger/issues/3032)).
- `relish test`: test apps listen on ports 2000–4999, outside every ephemeral range, and cleanup no longer fails with a 500 when the lease reaper cleans the same lease ([#3165](https://github.com/reliaburger/reliaburger/issues/3165), [#3117](https://github.com/reliaburger/reliaburger/issues/3117)).
- `relish dev create` no longer hangs at "starting bun agents" ([#2975](https://github.com/reliaburger/reliaburger/issues/2975)); `relish agent source` sees code below a file's first `#[cfg(test)]` ([#3024](https://github.com/reliaburger/reliaburger/issues/3024)); on macOS a one-shot exec of a missing program reports the start failure under load ([#3074](https://github.com/reliaburger/reliaburger/issues/3074)).
- Release tooling and flakes: tests fail if they leave anything in `$TMPDIR` or a process behind, test ports are leased, the power-cut lanes link with LLD in their VM, the discovery reboot lane no longer compares a backend's health, and a lib-only test build compiles the crate once ([#3145](https://github.com/reliaburger/reliaburger/issues/3145), [#3150](https://github.com/reliaburger/reliaburger/issues/3150), [#3151](https://github.com/reliaburger/reliaburger/issues/3151), [#3030](https://github.com/reliaburger/reliaburger/issues/3030), [#3078](https://github.com/reliaburger/reliaburger/issues/3078), [#3198](https://github.com/reliaburger/reliaburger/issues/3198), [#3200](https://github.com/reliaburger/reliaburger/issues/3200), [#3190](https://github.com/reliaburger/reliaburger/issues/3190)).

### Known issues

- A drain waits until its deadline on a replica no other node can take (it needs labels only its node has, the others have no room, or they're cordoned), and `relish drain status` lists it as moving; `relish uncordon` or a placement change ends it. Fixed in 0.4.2 ([#3218](https://github.com/reliaburger/reliaburger/issues/3218)).
- An OS rollout's own events are mostly missing from the timeline, lost to its reboots ([#3212](https://github.com/reliaburger/reliaburger/issues/3212)); a returning node's ingress can answer 404 before it has its routes ([#3213](https://github.com/reliaburger/reliaburger/issues/3213)); `relish wtf` warns about a moving app's stop without naming the move ([#3214](https://github.com/reliaburger/reliaburger/issues/3214)); `relish nodes` can show a node the OS rollout still holds as uncordoned for a few seconds ([#3215](https://github.com/reliaburger/reliaburger/issues/3215)).
- A cold move copies the whole volume while the replica is stopped: there's no pre-copy, so a large volume means a long outage for that replica ([#3149](https://github.com/reliaburger/reliaburger/issues/3149), [#3142](https://github.com/reliaburger/reliaburger/issues/3142)).
- Cold-move progress: a retried import can be cancelled as stalled ([#3175](https://github.com/reliaburger/reliaburger/issues/3175)), a volume of many empty or tiny files can read as stalled ([#3176](https://github.com/reliaburger/reliaburger/issues/3176)), and `relish move status` shows no progress while the source hashes ([#3178](https://github.com/reliaburger/reliaburger/issues/3178), [#3179](https://github.com/reliaburger/reliaburger/issues/3179)).
- `relish os resume --skip-drain NODE` outlives the drain it was for, so a node whose update fails and is retried skips its next drain too ([#3197](https://github.com/reliaburger/reliaburger/issues/3197)).
- A drain restarted by a new leader logs its node's cordon again in the timeline ([#3206](https://github.com/reliaburger/reliaburger/issues/3206)), and the `placement.drain_moved` rule attributes a scale-in's stop on a draining node to the drain ([#3194](https://github.com/reliaburger/reliaburger/issues/3194)).

## [0.4.0] - 2026-12-18

The front door: ACME certificates for the ingress, an ingress address that fails over between nodes without a load balancer, and health checks that tell starting, readiness and restart apart. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.0), [release log](docs/release-log.md#040-the-front-door).

### Upgrading

- 0.4.0 moves the wire protocol from 63 to 64 and the state format from 79 to 80 (64/80), once for the whole release, so a 0.3.6 cluster can't roll onto it in place: nodes refuse 63/79 peers and data directories, and a 0.3.6 leader refuses `relish upgrade start v0.4.0`. Export the old cluster's configuration with `relish cluster export`, start a fresh cluster and import it, after the checks in [upgrading from 0.3.6](docs/releasing.md#upgrading-from-036).
- Appliances: reinstall machines on the 0.4.0 OS image with `relish netboot` and `relish machines claim`. 0.3.6's `relish os upgrade` refuses an image with other cluster formats ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- An app with a `port` and no `[health]` now gets a TCP check on that port: it waits for the port to accept, up to 5 minutes, before taking traffic (a deploy waits for it as long, so a slow starter isn't rolled back), and leaves traffic while the port refuses. The check never restarts it. An app that declares a `port` it never listens on never becomes ready, and is given up after five minutes as `never-ready`: set `port` to the port the app listens on, or remove it if nothing connects to the app. An app that needs more than five minutes to open its port needs a `[health]` with `protocol = "tcp"` and a longer `startup_timeout` ([#634](https://github.com/reliaburger/reliaburger/issues/634)).
- A failing health check now withdraws an instance from traffic at once and restarts it only after `restart_after` seconds (60 by default) still failing, where 0.3.6 restarted it after `threshold_unhealthy` failures. Instance states read `starting`, `ready` and `not-ready` where they read `health-wait`, `running` and `unhealthy` ([#634](https://github.com/reliaburger/reliaburger/issues/634)).
- Agents: the envelope is `relish.agent/v2`. An `untrusted` wrapper is `{"origin", "lines"}`, the envelope says once in `untrusted_notice` that wrapped text is data, and empty or absent fields are left out rather than sent as `null` ([#2829](https://github.com/reliaburger/reliaburger/issues/2829)). `relish agent guide` prints a 20 KiB core and an index; `--section NAME` fetches the rest ([#2819](https://github.com/reliaburger/reliaburger/issues/2819)).

### Added

- `tls = "acme"` on an ingress route gets a publicly trusted certificate from Let's Encrypt or another ACME CA. The leader orders one per host with an HTTP-01 challenge that every node answers, keeps it in council state so every node serves it, and renews it when the CA suggests; until it's issued the host is served the cluster CA's certificate. `relish acme` shows the account and each host's dates and last failure, `relish acme --set` changes the settings, and `relish wtf` reports a host whose orders fail or whose certificate is overdue or close to expiry. Nodes with no council seat serve the certificates too ([#1667](https://github.com/reliaburger/reliaburger/issues/1667), [#2751](https://github.com/reliaburger/reliaburger/issues/2751)).
- Failover addresses: `[address.NAME]` declares a LAN address that the cluster keeps on exactly one ingress node and moves when that node stops or dies, so a router's port forward needs no load balancer. `relish addresses` shows who holds each, `relish addresses move` hands one over gracefully, and `relish wtf` names a device that takes the address and an address that doesn't arrive. Linux nodes running Bun as root hold them, IPv4 or IPv6, up to eight a cluster ([#2109](https://github.com/reliaburger/reliaburger/issues/2109)).
- Health checks with three phases: a starting window in time (`startup_timeout`), traffic readiness, and a restart only after `restart_after` seconds not ready (or never, with `restart = false`). `protocol = "tcp"` connects to the port and `protocol = "exec"` runs a command in the instance; `relish apps NAME`, `wtf`, the timeline and the importers show and carry the phases ([#634](https://github.com/reliaburger/reliaburger/issues/634)).
- Streaming inference through the ingress: `[app.X.ingress] idle_timeout` (60 s by default, at most 1 h) and `max_request_body` per route; a long request body streams to the app instead of being buffered, and `relish routes` shows each route's body limit ([#1215](https://github.com/reliaburger/reliaburger/issues/1215)).
- An app that names no `stop_signal` gets its image's `STOPSIGNAL`, as Docker and Kubernetes do, and a retirement waits out the app's pre-stop time and its sidecars' stops ([#1309](https://github.com/reliaburger/reliaburger/issues/1309)).
- Pickle keeps each repository's newest `[images] keep_tags` tags (50 by default, 0 keeps all) and untags older ones no app, job or rollback pins ([#2539](https://github.com/reliaburger/reliaburger/issues/2539)).
- `relish metrics` shows p50, p95 and p99 for histograms, and `relish top` and `relish agent context` show request rate beside latency ([#2848](https://github.com/reliaburger/reliaburger/issues/2848), [#2849](https://github.com/reliaburger/reliaburger/issues/2849)).
- `relish agent fault list` and the `fault_list` MCP tool list every active fault the token may see, on every node ([#2846](https://github.com/reliaburger/reliaburger/issues/2846)).
- `relish wtf` warns when a node's runc can miss a fast exec's exit (runc#5208), and the appliance builds runc 1.4.4 from pinned upstream source instead of Ubuntu's package ([#2897](https://github.com/reliaburger/reliaburger/issues/2897), [#2909](https://github.com/reliaburger/reliaburger/issues/2909)).

### Changed

- Bun locks all of its code, and its shared libraries' code, in memory at startup, on a thread of its own, where 0.3.6 locked pages only once they'd run: about 123 MiB, which `[node] lock_code_in_memory = false` gives back ([#2726](https://github.com/reliaburger/reliaburger/issues/2726)).
- Failure detection at 1,000 nodes: the council lists 100 stopped nodes as down in 7 to 12 s, against 21 s on 0.3.5, and each worker keeps one reporting connection open to the leader, so the leader's report listener no longer overflows ([#2605](https://github.com/reliaburger/reliaburger/issues/2605)).
- `relish exec` of a command the instance doesn't have exits `127` with `command not found in the instance`, not `1` ([#2816](https://github.com/reliaburger/reliaburger/issues/2816), [#2830](https://github.com/reliaburger/reliaburger/issues/2830)).
- The process runtime is Ready: the release gate runs a node with `bun --runtime process` ([#2646](https://github.com/reliaburger/reliaburger/issues/2646)).

### Fixed

- Security: a proposal's view no longer shows the first digits of an unsalted hash of the raw spec, which let a reader test guesses at a weak plain secret offline; readers see a hash of the redacted spec ([#2865](https://github.com/reliaburger/reliaburger/issues/2865)).
- Security: rootful Bun bind-mounts the host path it opened without following links, so a path swapped for a symlink after the check fails the start ([#2644](https://github.com/reliaburger/reliaburger/issues/2644)).
- Agent-loop turns no longer wait on the disk where the 0.3.6 gate saw them: an executor's control-socket listener closes on the blocking pool, and cold code is locked before it runs ([#2924](https://github.com/reliaburger/reliaburger/issues/2924), [#2726](https://github.com/reliaburger/reliaburger/issues/2726)).
- `relish mcp` mints its own read-only agent token again ([#2923](https://github.com/reliaburger/reliaburger/issues/2923)), and `relish logs` asks Suspect nodes too and names a down node's state, so a tail no longer comes back stale while a node is briefly Suspect ([#2926](https://github.com/reliaburger/reliaburger/issues/2926)).
- Bun's memory no longer grows during a write stall: a follower lets at most four Raft appends in at once ([#2888](https://github.com/reliaburger/reliaburger/issues/2888)).
- Raft: a log entry too large to send within a heartbeat no longer livelocks a far-behind follower, and multi-MiB appends are encoded and decoded off the runtime workers ([#2786](https://github.com/reliaburger/reliaburger/issues/2786), [#2787](https://github.com/reliaburger/reliaburger/issues/2787), [#2836](https://github.com/reliaburger/reliaburger/issues/2836)).
- Concurrent `relish scale`, `relish set env` and `relish apply` no longer lose an update: stored-spec changes are fenced on the app's revision ([#2872](https://github.com/reliaburger/reliaburger/issues/2872)); `scale` and `set env` refuse test-lease namespaces up front ([#2873](https://github.com/reliaburger/reliaburger/issues/2873)).
- After a Bun restart, an instance keeps its own spec, so a halted roll's old replica no longer reads as the new one ([#2619](https://github.com/reliaburger/reliaburger/issues/2619), [#2802](https://github.com/reliaburger/reliaburger/issues/2802)).
- Rollouts: a replacement gets its workload identity before its health check, so an app that needs mutual TLS to pass it can be updated; a replacement on a node full of job executors makes job work yield instead of rolling back ([#3005](https://github.com/reliaburger/reliaburger/issues/3005), [#2699](https://github.com/reliaburger/reliaburger/issues/2699)).
- `relish exec` reaches an instance withdrawn as not ready ([#3001](https://github.com/reliaburger/reliaburger/issues/3001)).
- Certificates and registry: a Node CA finalise counts a node only once it installed its new leaf; Bun's registry client follows Node CA renewals; peer blob pulls have an idle timeout instead of a 30 s whole-blob deadline, so large images replicate on slow disks; and Pickle refuses an out-of-order upload chunk with 416 ([#2720](https://github.com/reliaburger/reliaburger/issues/2720), [#2770](https://github.com/reliaburger/reliaburger/issues/2770), [#2773](https://github.com/reliaburger/reliaburger/issues/2773), [#2539](https://github.com/reliaburger/reliaburger/issues/2539)).
- `relish secret rotate` sent to a follower reaches the leader ([#2701](https://github.com/reliaburger/reliaburger/issues/2701)).
- Diagnostics: an app on an unreachable node reads as unknown in `apps`, `explain --placement` and the timeline; `relish apps` shows an autoscaled app's desired count from the autoscaler; a job run held back because every node is withheld says why; `relish status` says when its last-hour job counts are a lower bound; and a replica-minimum refusal names the kills that still count ([#2867](https://github.com/reliaburger/reliaburger/issues/2867), [#2684](https://github.com/reliaburger/reliaburger/issues/2684), [#2763](https://github.com/reliaburger/reliaburger/issues/2763), [#2643](https://github.com/reliaburger/reliaburger/issues/2643), [#2833](https://github.com/reliaburger/reliaburger/issues/2833)).
- Faults: a delay fault no longer fails when a job attempt's network interface goes while `tc` programs it ([#3002](https://github.com/reliaburger/reliaburger/issues/3002)).
- Metrics and rollups flush every 10,000 rows, not 50,000, after 0.3.5's day run saw 11% fewer host jobs a second and about 50% more Bun memory than 0.2.8's ([#2663](https://github.com/reliaburger/reliaburger/issues/2663)).
- The process runtime tidies an instance's leftover exec and temporary files after a crash ([#2363](https://github.com/reliaburger/reliaburger/issues/2363)).
- `relish netboot`: a restarted `--reinstall --wipe` run remembers earlier installs, and its log lines say the right thing with `--reinstall` on; the quickstart's power-off no longer prints a Lima SSH error when the session drops ([#2885](https://github.com/reliaburger/reliaburger/issues/2885), [#2624](https://github.com/reliaburger/reliaburger/issues/2624), [#2935](https://github.com/reliaburger/reliaburger/issues/2935)).
- Docs: the manual says `relish fault cpu` caps an app's CPU rather than burning it, that service VIPs are exempt from egress allowlists, and which node `relish exec` runs on ([#2683](https://github.com/reliaburger/reliaburger/issues/2683), [#2685](https://github.com/reliaburger/reliaburger/issues/2685), [#2682](https://github.com/reliaburger/reliaburger/issues/2682)).
- Release tooling, dependencies and flakes: the soak's leak check no longer reads a replica that started mid-snapshot as a leak, `make test-linux` links on arm64 Linux, the zstd and RUSTSEC-2026-0620 audit exceptions are gone (DataFusion 56, age 0.13), and the wall-clock test sweep and six flakes are fixed: #2679, #2680, #2741, #2743, #2744 and #2961 ([#2925](https://github.com/reliaburger/reliaburger/issues/2925), [#2928](https://github.com/reliaburger/reliaburger/issues/2928), [#1366](https://github.com/reliaburger/reliaburger/issues/1366), [#2568](https://github.com/reliaburger/reliaburger/issues/2568), [#2801](https://github.com/reliaburger/reliaburger/issues/2801)).

### Known issues

- A runtime worker can still fault on Bun's locked code and hold an agent-loop turn past its 1 s budget: the kernel's memory compaction splits locked page-cache folios and drops their mappings. The gate's V02 fast tier saw one 778 ms stall; the fix, `vm.compact_unevictable_allowed=0` on the appliance and the quickstart guest, is in 0.4.1 ([#3012](https://github.com/reliaburger/reliaburger/issues/3012)).

## [0.3.6] - 2026-12-12

Reliability and the everyday tools: an interactive `relish exec`, `relish port-forward`, Compose import, a cluster export that carries your configuration across a format bump, the fixes the freeze found, and a release gate that exercises about 30 more features. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.6), [release log](docs/release-log.md#036-reliability-and-the-everyday-tools).

### Upgrading

- 0.3.6 moves the state format from 78 to 79 (63/79; the protocol stays at 63), once for the whole release, so a 0.3.5 cluster can't roll onto it in place: nodes refuse 63/78 peers and data directories, and a 0.3.5 leader refuses `relish upgrade start v0.3.6`. Start a fresh cluster, after the checks in [upgrading from 0.3.5](docs/releasing.md#upgrading-from-035). `relish cluster export` is new here, so a 0.3.5 cluster can't export itself; from 0.3.6 on it carries your configuration across the next bump ([#2108](https://github.com/reliaburger/reliaburger/issues/2108)).
- Appliances: reinstall machines on the 0.3.6 OS image with `relish netboot` and `relish machines claim`. 0.3.5's `relish os upgrade` refuses an image with other cluster formats ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- Placement spreads by default: set `[placement] strategy = "pack"` on an app that relied on the old bin-packing ([#2859](https://github.com/reliaburger/reliaburger/issues/2859)).

### Added

- Interactive `relish exec`: output streams as the command writes it, `-i` sends stdin, `-t` gives the command a terminal, and `--instance` picks one instance. `-o json` stays the one-shot exec that agents and MCP use, and answers in the agent envelope, failures included. Every container mounts its own `/dev/pts`, which `runc exec --tty` needs ([#710](https://github.com/reliaburger/reliaburger/issues/710), [#2815](https://github.com/reliaburger/reliaburger/issues/2815)).
- `relish import -f compose.yaml` reads a Docker Compose file: services become apps and one-shot services `run_before` jobs, with the same three-part report (converted, approximated, dropped), `-o json` and `--strict` as the Kubernetes importer. A Compose file beside an override file is refused rather than merged in a guessed order ([#2110](https://github.com/reliaburger/reliaburger/issues/2110)).
- `relish cluster export DIR --seal-to KEY` writes a cluster's apps, scheduled jobs, namespaces, quotas, permissions, policies and sealed secrets as the TOML `relish apply` takes, and `relish cluster import DIR --key FILE` applies it to another cluster; `relish secret keygen` makes the age key pair. It's a logical export with a format of its own, so a `protocol` or `state` bump doesn't break it ([#2108](https://github.com/reliaburger/reliaburger/issues/2108)).
- `relish set env APP KEY=VALUE [--unset KEY]` changes an app's environment without a manifest file, and `relish apply -f -` reads one from standard input. The leader makes the change on the spec it holds, so secrets stay sealed, and it's an ordinary deploy with its audit record. An agent can ask for the same change with `relish agent propose set-env` ([#2858](https://github.com/reliaburger/reliaburger/issues/2858)).
- CPU throttling is tracked per instance by default, from each instance's cgroup `cpu.stat` (`process_cpu_periods_total`, `process_cpu_throttled_periods_total`, `process_cpu_throttled_seconds_total`). `relish wtf` and `relish agent context` raise a `cpu-throttling` warning only when an app has been throttled for 25% of its periods over 5 minutes at every mark for 15 minutes, and say so, without a finding, while its CPU autoscaler still has room ([#2847](https://github.com/reliaburger/reliaburger/issues/2847), [#2880](https://github.com/reliaburger/reliaburger/issues/2880)).
- Faults on the app they affect: `relish wtf --app` checks the faults, each app a fault acts on gets a `fault-on-app` warning naming the fault, who injected it, when and for how long, and fault listings show when a fault started, its duration, its reason and its namespace ([#2841](https://github.com/reliaburger/reliaburger/issues/2841), [#2842](https://github.com/reliaburger/reliaburger/issues/2842), [#2843](https://github.com/reliaburger/reliaburger/issues/2843)).
- Agent reads the benchmark asked for: `relish agent spec APP` (and an MCP `spec` tool) reads an app's spec with plain env values shown and secrets hidden, `relish agent explain --placement APP` takes an app name, `relish agent guide --section` takes a command name and suggests the closest section, and `relish agent report --collect` gathers its own evidence, `--evidence -` reads it from standard input, and MCP offers a report as a draft that writes nothing ([#2792](https://github.com/reliaburger/reliaburger/issues/2792), [#2793](https://github.com/reliaburger/reliaburger/issues/2793), [#2794](https://github.com/reliaburger/reliaburger/issues/2794), [#2795](https://github.com/reliaburger/reliaburger/issues/2795), [#2796](https://github.com/reliaburger/reliaburger/issues/2796), [#2857](https://github.com/reliaburger/reliaburger/issues/2857)).
- `relish status -n NS` (and `relish apps -n`) confines the summary to one namespace ([#2878](https://github.com/reliaburger/reliaburger/issues/2878)).
- `relish port-forward <namespace>/<app>[:instance] <local>:<remote>` tunnels a local port to one port of one running instance over the API connection, with the caller's token and `relish exec`'s authorisation. TCP only; each connection is audited as `app.port_forward`, nothing is published or left on the node, and the forward ends, saying so, when its instance stops or is replaced. A runc instance is reached on any port in its own network namespace, a host app only on its own `port`. The node relay streams the tunnel to the node that runs the instance ([#2111](https://github.com/reliaburger/reliaburger/issues/2111)).
- `[node] lock_code_in_memory = false` turns off the lock that keeps Bun's code pages in memory (on by default). The lock pins about 100 MB on a 2 GB node; without it, agent-loop turns can stall again under memory pressure. Bun says once at startup when it's off ([#2757](https://github.com/reliaburger/reliaburger/issues/2757)).
- `[alerts.thresholds]` sets the four built-in alert rules' percentages per node: `cpu_throttle`, `oom_risk`, `memory_high` and `disk_high`. Bun refuses a value outside (0, 100] and a `memory_high` above `oom_risk`, and each alert's description quotes the value in force ([#2757](https://github.com/reliaburger/reliaburger/issues/2757)).

### Changed

- `relish agent context` leads to the answer: each finding names its `nodes`, a crash loop carries the app's `first_error` line (inside `untrusted`), and `next` starts with the command that usually finishes the job (`relish agent logs APP --tail 20`, `relish agent spec APP`), with `explain` last, for a suspected Reliaburger bug. It lists 10 events, not 20, offers no bigger budget when only old events were cut, and `data.status` keeps the summary's `apps` section, not the whole summary (`relish status -o json` has it). `relish mcp`'s instructions say where to start and when to stop, and a command guessed from kubectl (`relish get app web`, `relish faults`, `relish agent apps`) gets the exact command as its suggestion ([#2828](https://github.com/reliaburger/reliaburger/issues/2828)).
- The built-in memory alerts fire later: `memory_high` (warning) above 85% for 10 minutes, was 70%, and `oom_risk` (critical) above 95% for 2 minutes, was 85%. `cpu_throttle` (90%) and `disk_high` (80%) are unchanged ([#2757](https://github.com/reliaburger/reliaburger/issues/2757)).
- The scheduler spreads by default: an app goes to the node emptiest in CPU and memory after placing it, as Kubernetes' `LeastAllocated` does, and an app with no request counts as 100m and 200 MiB when nodes are ranked, so a fleet of request-less apps no longer lands on one node. `[placement] strategy = "pack"` asks for the old bin-packing ([#2859](https://github.com/reliaburger/reliaburger/issues/2859)).
- One injected fault has one id: a fault routed to several nodes is one injection, listed once with the nodes it's on, and clearing any copy clears them all. `relish fault clear` with no target clears what your token may clear without asking for `--node` or `--acknowledge`, and a namespace-scoped token can list and clear its own faults across the cluster ([#2876](https://github.com/reliaburger/reliaburger/issues/2876), [#2877](https://github.com/reliaburger/reliaburger/issues/2877), [#2844](https://github.com/reliaburger/reliaburger/issues/2844)).
- What agents see: `relish wtf` names a dead node as the cause of its pinned apps' findings, an app on a suspect or dead node reads as unknown rather than unplaceable or down (in `wtf`, the dashboard and `inspect`), an autoscaled app's desired replicas are the autoscaler's count, agent answers alias IP addresses, and proposal diffs hide values under secret-looking names ([#2809](https://github.com/reliaburger/reliaburger/issues/2809), [#2826](https://github.com/reliaburger/reliaburger/issues/2826), [#2835](https://github.com/reliaburger/reliaburger/issues/2835), [#2895](https://github.com/reliaburger/reliaburger/issues/2895), [#2810](https://github.com/reliaburger/reliaburger/issues/2810), [#2861](https://github.com/reliaburger/reliaburger/issues/2861)).
- A node cut off from the council answers `503`, not `401 invalid token`, for a token it can't check, and audits it ([#2822](https://github.com/reliaburger/reliaburger/issues/2822)).
- Autoscaling measures an instance's cgroup, children included, not the runc launcher's process, so CPU and memory autoscaling now scale runc apps; its window counts back from the newest complete minute, and an app without metrics says so ([#2711](https://github.com/reliaburger/reliaburger/issues/2711), [#2722](https://github.com/reliaburger/reliaburger/issues/2722), [#2882](https://github.com/reliaburger/reliaburger/issues/2882)).

### Fixed

- **Security:** a volume snapshot export followed symbolic links, so a workload could plant a link in its volume and have Bun, as root, archive any host file into the snapshot destination. It now archives the link itself. Only nodes with a snapshot `upload_url` were affected; every release from 0.1.0 to 0.3.5 had it ([#2917](https://github.com/reliaburger/reliaburger/issues/2917)).
- **Security:** an image layer could change the mode of any host file. On a node that shifts image owners into a user namespace, a hard link to a symlink got past the unpack's containment check, and the owner shift's `chmod` followed it out of the root filesystem. The shift now checks each entry on disk and never sets a symlink's mode, and every unpack site has escape tests. Only nodes that unpack with an owner shift (runc in a user namespace) were affected; every release from 0.1.0 to 0.3.5 had it ([#2918](https://github.com/reliaburger/reliaburger/issues/2918)).
- Re-applying an earlier job manifest after a later one starts a new deployment, instead of being a silent no-op ([#2637](https://github.com/reliaburger/reliaburger/issues/2637)).
- Bun restarts on a node running an app with a sidecar, and firewall sync uses each sidecar's stored cgroup instead of running `runc state` for every sidecar on every tick ([#2693](https://github.com/reliaburger/reliaburger/issues/2693), [#2727](https://github.com/reliaburger/reliaburger/issues/2727)).
- Deploys: an init container's completion wait asks again, within a hard deadline, before it fails a deploy; a runc launch that fails (a program not found) fails the start with runc's reason; a held app's replicas are restored when a node loses them; and a rollout's finalisation waits out a slow runtime inventory instead of failing and leaking replacements ([#2293](https://github.com/reliaburger/reliaburger/issues/2293), [#2689](https://github.com/reliaburger/reliaburger/issues/2689), [#2700](https://github.com/reliaburger/reliaburger/issues/2700), [#2710](https://github.com/reliaburger/reliaburger/issues/2710)).
- Traffic during a change: a one-replica rolling deploy waits until its replacement is routed before retiring the old instance, a blue-green cut-over publishes green before withdrawing blue, and a WebSocket to a backend on another node closes with `1001` on a roll, not a bare EOF ([#2748](https://github.com/reliaburger/reliaburger/issues/2748), [#2714](https://github.com/reliaburger/reliaburger/issues/2714), [#2712](https://github.com/reliaburger/reliaburger/issues/2712)).
- Certificate rotation: cross-node routing keeps working after a Node CA rotation is finalised, a workload whose `ca.pem` still names the retired Workload CA is renewed, and a replica whose identity request failed during an upgrade is retried and restarted, never left failed ([#2713](https://github.com/reliaburger/reliaburger/issues/2713), [#2758](https://github.com/reliaburger/reliaburger/issues/2758), [#2756](https://github.com/reliaburger/reliaburger/issues/2756)).
- Jobs: cron runs are no longer placed on a drained, unready, retired or cordoned node; a single-task run reports without waiting on its log follower, and a cron occurrence skipped for overlap is logged; and a runc exec whose exit runc missed still answers ([#2754](https://github.com/reliaburger/reliaburger/issues/2754), [#2879](https://github.com/reliaburger/reliaburger/issues/2879), [#2881](https://github.com/reliaburger/reliaburger/issues/2881)).
- `relish exec` right after a wait no longer answers `404 app not found`, and a node's exec 404 names the node and where the app is placed ([#2755](https://github.com/reliaburger/reliaburger/issues/2755), [#2764](https://github.com/reliaburger/reliaburger/issues/2764)).
- The upgrade status reads its marker and history on the blocking pool, not on a runtime worker, where an 800 ms read stalled the agent loop ([#2915](https://github.com/reliaburger/reliaburger/issues/2915)).
- `relish test`'s firewall probes tell a refusal from a denial, and a probe that reached its target no longer reads as a failure ([#2886](https://github.com/reliaburger/reliaburger/issues/2886), [#2910](https://github.com/reliaburger/reliaburger/issues/2910)).
- The appliance orders its first boot's filesystem check after the partition table is written, so a trial boot no longer resets 9 s in and spends a try ([#2626](https://github.com/reliaburger/reliaburger/issues/2626)).
- Release tooling and flakes: the soak record counts a pulse that ran and failed once, `bun-memory.awk` finds the 26.04 guest's thread arenas, the staged install reads a TUI capture as the screen showed it, and eleven flakes are fixed, each with its cause found first: #2742, #2767, #2771, #2778, #2783, #2789, #2804, #2862, #2863, #2870 and #2902 ([#2889](https://github.com/reliaburger/reliaburger/issues/2889), [#2890](https://github.com/reliaburger/reliaburger/issues/2890), [#2921](https://github.com/reliaburger/reliaburger/issues/2921)).

### Known issues

- A runtime worker can still block on the disk and hold an agent-loop turn past its 1 s budget: an executor's control-socket listener is closed on a worker, which waits on the ext4 journal under write load (the gate's V02 fast tier saw two such turns, [#2924](https://github.com/reliaburger/reliaburger/issues/2924)), and Bun's code pages are locked only once they've run, so the first use of cold code after a restart can fault from a busy disk ([#2726](https://github.com/reliaburger/reliaburger/issues/2726)). Both go to 0.4.0.
- `relish logs` asks only nodes gossip marks Alive, so while a node is briefly Suspect a `--tail` can come back stale, with a warning that says "not in the membership table" ([#2926](https://github.com/reliaburger/reliaburger/issues/2926)).
- `relish mcp`'s diagnose failed with an API error on the staged installs, and the check that it made its own read-only token failed too; the cause isn't known yet ([#2923](https://github.com/reliaburger/reliaburger/issues/2923)).
- Bun's resident memory rises by 60 to 130 MiB during a minutes-long write stall and hasn't been seen to come back ([#2888](https://github.com/reliaburger/reliaburger/issues/2888)).

## [0.3.5] - 2026-12-04

Proof: agent-guided setup and teardown over SSH, the gym as a benchmark any agent can run against Reliaburger and k3s, a worked-examples gallery, a lite profile for 1 GiB machines, and the Wyse lab's exit test. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.5), [release log](docs/release-log.md#035-proof).

### Upgrading

- 0.3.5 moves the wire protocol from 62 to 63 and the state format from 77 to 78 (63/78), once for the whole release, so a 0.3.4 cluster can't roll onto it in place: nodes refuse 62/77 peers and data directories, and a 0.3.4 leader refuses `relish upgrade start v0.3.5`. Start a fresh cluster, after the checks in [upgrading from 0.3.4](docs/releasing.md#upgrading-from-034). This holds for a one-node cluster too ([#2611](https://github.com/reliaburger/reliaburger/issues/2611)).
- Appliances: reinstall machines on the 0.3.5 OS image with `relish netboot` and `relish machines claim`; don't run `relish os upgrade` from a 0.3.4 image. 0.3.5's `relish` refuses that rollout, but 0.3.4's `relish` and Bun don't check it ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).

### Added

- The release gate follows the agent setup playbook as written: `qualify-ssh-setup.sh --agent-cloud-init` boots VMs from the manual's `agent-cloud-init` block and checks `relish setup --ssh -o json`, its `next` commands and the removal steps, and `qualify-staged-install.sh --agent` installs with `install.sh --install-only`, runs `relish setup --quickstart -o json` and then the report's own `teardown` ([#2557](https://github.com/reliaburger/reliaburger/issues/2557)).
- A benchmark anyone can run: `python3 scripts/gym/gym.py bench` plants the gym's five scenarios on Reliaburger or, with `--platform k8s`, on k3s, five runs each, with any agent behind `--solver command:PATH`, and writes a versioned `benchmark.json` of each run's outcome, time, tokens, cost, commands and unrequested changes. `gym.py contract` prints what the agent gets and owes, `gym.py validate` checks a result, and the [benchmark page](https://reliaburger.com/compare/benchmark) gives the method, its limits and how to send a run; its results are still to come ([#2558](https://github.com/reliaburger/reliaburger/issues/2558), [#1679](https://github.com/reliaburger/reliaburger/issues/1679)).
- A [worked-examples gallery](https://reliaburger.com/examples): a web app with Postgres, a worker with a Redis queue, a cron job, a static site behind the ingress, an app imported from Kubernetes YAML and a batch array, each with its full config, commands and expected output, and each checked by the portable suite. It's linked from the homepage and `llms.txt` ([#2559](https://github.com/reliaburger/reliaburger/issues/2559)).
- The appliance console's Cluster tab counts gossip updates out as well as in, and `/v1/cluster/summary` carries `updates_sent`; a 0.3.4 node's summary, which lacks it, still parses. The appliance lab types each tab's key on the VM's keyboard and checks what it draws ([#2150](https://github.com/reliaburger/reliaburger/issues/2150)).
- `relish setup --ssh MACHINES --remove` takes a cluster built over SSH back off its machines: it checks every machine first and changes nothing if one fails, asks before it removes anything unless `--yes`, then stops the unit and its workloads, unmounts, and deletes the files, binaries, nftables tables, forwarding rules and eBPF pins, and finally this machine's state for the cluster. A second run finds every machine clean. An SSH setup report's `teardown` is now this command, and the playbook quotes it ([#2574](https://github.com/reliaburger/reliaburger/issues/2574)).
- `relish wtf` has an `environment` check: it warns `environment-overrides-context` when `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN` or `RELIABURGER_CA_CERT` overrides the saved context. Only the CLI's `wtf` runs it, since it reads this machine ([#2595](https://github.com/reliaburger/reliaburger/issues/2595)).
- The appliance arms the machine's hardware watchdog (`RuntimeWatchdogSec=20s`, `RebootWatchdogSec=2min`), and the image loads the Wyse 3040's `iTCO_wdt` and QEMU's `i6300esb` drivers, which Ubuntu blacklists. A kernel or PID 1 that hangs on a counted trial boot is reset by the hardware and still uses up a try, so the node falls back. A machine with no watchdog runs as before. QEMU checks it armed, without a device and with a halted kernel; a Wyse 3040 has yet to confirm `iTCO_wdt` ([#2582](https://github.com/reliaburger/reliaburger/issues/2582)).
- The MCP Registry entry is published by `promote.yml` itself, logging in with GitHub OIDC and checking the name, the tag's version and each bundle's digest first, so a release no longer needs the maintainer to publish it by hand. `make mcp-registry-publish TAG=...`, lost in a merge, is back for a re-publish ([#1695](https://github.com/reliaburger/reliaburger/issues/1695)).
- A lite profile for small machines: `relish setup --quickstart --profile lite` and `relish setup --ssh --profile lite` set up nodes that run in 1 GiB of RAM. Quickstart VMs get 1 GiB instead of 2 GiB, the SSH memory floor drops from 1,900 MiB to 900 MiB, metrics are sampled once a minute and flushed in smaller batches, and lite quickstart VMs get a larger connection-tracking table. A standard setup that won't fit says when lite would. `relish status` and `relish agent context` show each node's profile when some node isn't standard. Measured on 1 GiB VMs, Bun used 100–120 MiB idle or running the tour (part of [#2561](https://github.com/reliaburger/reliaburger/issues/2561)).

### Changed

- The agent setup playbook says what a setup report's `teardown` holds for each kind of cluster: the `run` command on a laptop, and over SSH the `relish setup --ssh ... --remove` command ([#2574](https://github.com/reliaburger/reliaburger/issues/2574)). A portable test holds the playbook to both reports' JSON fields ([#2557](https://github.com/reliaburger/reliaburger/issues/2557)).
- An idle node writes less to its disk. The leader records the cron minute in the Raft log only while some job has a schedule, instead of once a minute for good. Metrics and council rollups are saved every 10 minutes, or sooner once 50,000 rows are waiting, instead of every minute, and a routine metrics save syncs two files, not four. Queries still see unsaved samples, and a clean stop or upgrade saves everything, now waiting up to 30 s for the last rollups; a crash or power cut can lose up to 10 minutes of metrics and rollups, where it was 1 ([#2587](https://github.com/reliaburger/reliaburger/issues/2587)).
- A placement poll costs only the polling node's share: the leader keeps an index of each node's apps and of the nodes each rolling app holds, rebuilt only when the schedule, the apps, a rollout or the nodes' reports change, instead of working out every node's share for every app on each poll. Council CPU at 1,000 hollow nodes, steady, fell from 77% to 57%. The hollow-node harness times its applies from a process of its own, so its numbers no longer include its own starved runtime (1.5 s small applies at 1,000 nodes were the harness, not the cluster), records how late the fleet's runtime wakes, and `qualify-hollow-nodes.sh --ports` moves its port range ([#1412](https://github.com/reliaburger/reliaburger/issues/1412)).
- CI: a release train's gate PR into `main` waits for the appliance workflow's QEMU tests on its head commit, and goes red without a passing run, when it touches what the image is built from. That is now any change under `src/`, `ebpf/`, `build.rs`, `Cargo.toml` or `Cargo.lock`, since the image carries the PR's own `bun`, and `scripts/ci/appliance_gate.py` reads the list from the workflow so the two can't drift ([#2484](https://github.com/reliaburger/reliaburger/issues/2484)). The weekly appliance OS publish, from `main` on Mondays at 04:00 UTC, is back on. A test fails on any `.PHONY` make target without a rule.
- The benchmark page stays out of search engines until it has results ([#2558](https://github.com/reliaburger/reliaburger/issues/2558)).
- Gossip and the council reconciler scale to 1,000 nodes. A node that's behind on members gets the newest ones first and keeps exchanging with a peer that knows more until it has caught up, and a node that has just learnt of members syncs again sooner. Membership is published at most every 200 ms, without a digest, and a node outside the council skips the candidate ranking. At 1,000 hollow nodes in one process every node sees every member 33 s after the last start (251 s before), and the fleet uses half the CPU. No wire or state format change ([#1413](https://github.com/reliaburger/reliaburger/issues/1413)).

### Fixed

- `relish images` counts a hard-linked file once, and a sparse file by its allocated blocks, in UNPACKED: busybox showed 457.6 MB for a 1.9 MB image. An image with no size now says `unknown` (its unpacked copy hasn't been measured yet) or `none` (the answering node hasn't unpacked it) instead of `-`, and a size that leaves out an unmeasured copy shows as a lower bound with a `+` (`3.1 MB+`) ([#2576](https://github.com/reliaburger/reliaburger/issues/2576)).
- `relish local status` for a cluster that doesn't exist, or was destroyed, says `no local cluster named "NAME"` with the command to create one, and exits 5 with a `not_found` envelope under `-o json`, instead of printing `cluster initialisation failed` and an io error twice; `relish local start`, `stop` and `destroy` print the same envelope. No `relish` error prints its cause twice any more, and a portable test parses every error type in `src/` to keep it so ([#2577](https://github.com/reliaburger/reliaburger/issues/2577)).
- `relish apply --wait` waits until every node routes to every replica of an app with a port, not just until the replicas are healthy, so a client's first connect after it returns reaches the service. A connect to a service with no backend yet fails with `Connection refused`, not `Operation not permitted`. A node that doesn't answer for its routing holds the wait, and a replica on a node the app has moved off isn't waited on. A workload dialling a port a VIP doesn't serve gets `Operation not permitted`, so another namespace can't learn which ports a service declares, and a UDP `connect()` to a VIP with no backend fails rather than sending into nothing ([#2570](https://github.com/reliaburger/reliaburger/issues/2570)).
- `relish os upgrade`, and each node's OS staging, refuse an image whose Bun speaks other cluster formats than the cluster, naming both and pointing at a fresh cluster, instead of rolling a format change across live nodes. The formats come from a new `reliaburger-os_<version>.compatibility.json` in the release's signed `SHA256SUMS`, so an image from before 0.3.5 is refused. `relish os upgrade VERSION` takes `--key`. The check gives up after two minutes, refuses a release file over 1 MiB and asks the cluster again after a brief 503 ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- `relish image` and `relish os` errors, such as a failed download, no longer start with `cluster initialisation failed`, which belongs to `relish init` ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- Bun closes and reads files on the blocking pool, not on tokio's workers, where a close or read stuck on the filesystem journal stopped the runtime's timer and made a deadline-bounded agent-loop turn overrun its budget. The watchdog's thread snapshot names the file a stuck thread is waiting on, and the blocking-call lint flags tokio file opens, synchronous reads and a `std::fs::File` dropped in async code. This is part of the fix: the gate still caught a close on a worker and a page fault, listed under Known issues (part of [#2565](https://github.com/reliaburger/reliaburger/issues/2565)).
- An appliance whose counted trial boot hasn't completed 180 s after its kernel started reboots, so a boot check that hangs, is killed or can't reboot still uses up a try and the node falls back to its old version, instead of staying up on the trial one. Nodes updated from older images get the timer too ([#2245](https://github.com/reliaburger/reliaburger/issues/2245)).
- An appliance whose trial version has no tries left, and no other version on the disk to fall back to, stays up and says so on the console and in the journal, instead of rebooting every few minutes for good. Whether a version is out of tries depends on what else is on the disk, not on how many tries this image gives an update, so a node updating from 0.3.0–0.3.2, which gave three, still gets its third. Bun reports the update as failed, and `relish os upgrade` pauses the rollout there rather than counting that node done and moving the bad version to the next; that starts with rollouts a 0.3.5 leader drives. A node whose reboot failed after its update was installed no longer keeps reporting that failure once it boots the update and the boot passes. Until its boot check has finished, an appliance has the journal synced to disk every second, so a boot that hangs and is reset keeps its record up to its last few seconds ([#2581](https://github.com/reliaburger/reliaburger/issues/2581), [#2583](https://github.com/reliaburger/reliaburger/issues/2583)).
- A failed trial boot, from the boot check or the 180 s deadline, syncs and reboots at once instead of shutting down in order, so a process that ignores SIGTERM can no longer add 90 s to each try of a fallback. The sync and the reboot get 10 s each before the kernel is rebooted through sysrq, so a disk that stops answering can't hold a try up either. On the Wyse lab's 3040s a broken update now falls back in 8 min 40 s, and an update that never gets a network address in 7 min 41 s ([#2143](https://github.com/reliaburger/reliaburger/issues/2143)).
- `relish machines`, `relish cluster create --bare-metal` and `relish image seed` errors, such as a machine named twice, no longer start with `cluster initialisation failed` either ([#2577](https://github.com/reliaburger/reliaburger/issues/2577)).
- Bun's diagnostics go through a writer thread, so a slow or full stderr can no longer hold a runtime worker in `write(2)` and stall the node for seconds. When the queue is full, lines are dropped and Bun prints how many were dropped where the gap is; a panic message still goes straight to stderr, after the lines before it. `relish`'s output doesn't change, and the blocking-call lint flags `eprintln!`, `eprint!`, `println!` and `print!` in Bun's async code ([#2592](https://github.com/reliaburger/reliaburger/issues/2592)).
- `RELIABURGER_*` variables no longer override a freshly saved context silently. `relish machines claim`, `relish cluster create --bare-metal`, `relish setup --quickstart` and `relish setup --ssh` warn, naming each variable with its `unset` line (in `warnings` under `-o json`), and a 401 while variables override the context names them as the likely cause. A `RELIABURGER_ENDPOINT` that names one of the context's nodes gets the context's token and CA; any other endpoint never gets the context's token, and with no `RELIABURGER_TOKEN` its 401 says to set one or unset the endpoint. An empty `RELIABURGER_CA_CERT` counts as unset ([#2595](https://github.com/reliaburger/reliaburger/issues/2595)).
- A host app with a `port` and one replica can be redeployed with the default `[deploy]` table. The surge-first rollout started v2 while v1 held the port, so v2 failed to bind and the rollout rolled back, or the health wait heard v1 and counted v2 healthy. Such an app now rolls out stop-first whatever its `[deploy]` table says, as an app with a managed volume already did, so it's briefly down during a redeploy ([#2599](https://github.com/reliaburger/reliaburger/issues/2599)).
- A node that stops while the council is writing a Raft snapshot closes `snapshot.redb` before its state machine's last handle is dropped, so a restart or `relish council recover` straight after no longer fails with "Database already open", as the Raft log already did ([#2591](https://github.com/reliaburger/reliaburger/issues/2591)).
- A one-node cluster can upgrade itself. `relish upgrade start` always rolled back, because the new Bun waited for a peer to confirm it had rejoined and there was none. The old Bun now notes in its upgrade marker whether the node had live peers, and a node that was the only member counts as rejoined once it leads its own council; a node that had peers still needs one, so a node cut off mid-upgrade still reverts. This works from 0.3.5 to later releases with the same cluster formats; a 0.3.4 cluster, one node or more, is reinstalled to get 0.3.5, since the formats change (see Upgrading) ([#2607](https://github.com/reliaburger/reliaburger/issues/2607)).
- A scale-up that only partly fits no longer reports a failed, rolled-back rollout. When a node can't take its new share of the version it already runs, its refusal is a capacity refusal: the node retries later, the leader moves the replica that didn't fit, and the app shows `unschedulable: placed N of M replicas` if no node has room. `relish apps --unhealthy` used to say `RolloutFailed ... rolled back` while every replica kept serving ([#2609](https://github.com/reliaburger/reliaburger/issues/2609)).
- A volume snapshot export deletes its spool file before it returns, so the next export in a sweep sizes its spool from the free space without the last archive still on the disk ([#2600](https://github.com/reliaburger/reliaburger/issues/2600)).
- A host app (`exec` or `script`) with a `port` is published on that port, where it listens. Bun used to publish a port it had allocated and nothing listened on, so the ingress answered `502 Bad Gateway`, `relish resolve` named the wrong backend, the VIP refused connections and other nodes were sent to the wrong port. Replicas of one host app on a node share its port. A node refuses a second host app on the same port, and any of Bun's own ports. A container on the same node still can't reach a host app through its VIP, which [#2617](https://github.com/reliaburger/reliaburger/issues/2617) tracks ([#2601](https://github.com/reliaburger/reliaburger/issues/2601)).
- Retrying a roll that halted partway now rolls the replicas it left on the old version. With `auto_rollback = false`, or a failed restore, a halt left some replicas on each version while the node recorded the new one, so applying the new version again took an empty in-place change and reported the app converged while a replica still ran the old one. Bun now notes which instances a stopped rollout left behind, keeps the notes across a restart, and rolls those instead of changing in place. Old instances are replaced in ordinal order, so a halt no longer leaves two replicas on one ordinal and none on the next. A leader that restarts after such a halt still redeploys a held assignment to retire the leftover ([#2610](https://github.com/reliaburger/reliaburger/issues/2610)).
- Placement knows a host app (`exec` or `script`) holds its `port` on the node. It no longer puts a second replica of a host app on a node that already runs one, where it failed to bind and restarted in a loop, or a different host app on a port another one holds there. A replica with nowhere to go waits with the reason `host_port_taken` (`every node that could run it already has its port taken`), and a placement a spec change left stacked on a port is moved or retired. Image apps are unaffected: the node publishes their port on a host port it picks. `examples/phase-1/proc-multi-app.toml` and `proc-full-featured.toml` now run one replica of their host app ([#2611](https://github.com/reliaburger/reliaburger/issues/2611)).
- The appliance's systemd-networkd no longer manages container veths. Its `80-wired.network`, in the image and the installer, matched `Type=ether`, which a veth is too, so it configured every host-side `veth-*` and ran DHCP on each `vtc-*` peer until Bun moved it into the container: 762 networkd lines in 45 s of jobs on one Wyse 3040, and DHCP errors as the peer left. It now also matches `Kind=!veth`, so only physical NICs get DHCP ([#2620](https://github.com/reliaburger/reliaburger/issues/2620)).
- Tests: `runc_roles` and `self_upgrade` find process owners with `pkill` and `pgrep` in the C locale, since on macOS they gave up at the first command line on the host that wasn't valid UTF-8 ([#2598](https://github.com/reliaburger/reliaburger/issues/2598)). `test_ports` checks that its lease range lies below the host's ephemeral ports, and `lima_forwards.py` refuses a VM that forwards guest wildcard binds into it. On macOS a child process could inherit a socket from the test's port check and hold the port, so `cluster_failover` leases a fresh block for a node whose gossip port is taken, if the test hasn't handed out its address yet ([#2597](https://github.com/reliaburger/reliaburger/issues/2597)). `owned_task_arrays` checks a retired executor only once its slot is back, since the pool may already have forgotten it ([#2612](https://github.com/reliaburger/reliaburger/issues/2612)). The `relish mcp` test hangs up and waits for `relish mcp` to exit before it returns, so nextest no longer reports a passing test as leaking ([#2616](https://github.com/reliaburger/reliaburger/issues/2616)).

### Known issues

- A thread that runs the agent loop can still block on the disk: a file close that runs on a Tokio worker, or a page fault while the filesystem journal is busy, holds up the runtime, so a deadline-bounded agent-loop turn runs past its deadline. Each jobs soak of the release gate had one such turn, of 1,061 ms and 1,221 ms against the 1 s budget ([#2565](https://github.com/reliaburger/reliaburger/issues/2565)).

## [0.3.4] - 2026-11-30

The November code audit: fixes from a section-by-section audit of the code, across the council, jobs, metrics and logs, images and the registry, ingress, DNS, gossip, containers, the appliance and CI. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.4), [release log](docs/release-log.md#034-the-november-code-audit).

### Upgrading

- 0.3.4 moves the wire protocol from 61 to 62 and the state format from 76 to 77, once for the whole release, so a 0.3.3 cluster can't roll onto it in place: nodes refuse 61/76 peers and data directories, and a 0.3.3 leader refuses `relish upgrade start v0.3.4`. Start a fresh cluster, after the checks in [upgrading from 0.3.3](docs/releasing.md#upgrading-from-033) ([#2367](https://github.com/reliaburger/reliaburger/issues/2367)).
- Appliances: reinstall machines on the 0.3.4 OS image with `relish netboot` and `relish machines claim`; don't run `relish os upgrade` from a 0.3.3 image, because the cluster formats changed and the OS rollout doesn't yet refuse that ([#2566](https://github.com/reliaburger/reliaburger/issues/2566)).
- `[node] name` must be one DNS label (1 to 63 lowercase letters, digits and `-`). Bun refuses to start otherwise, and `relish join-token create`, the join handler and `relish join` refuse such a name. Rename any node that breaks the rule; there's no migration before 1.0 ([#2394](https://github.com/reliaburger/reliaburger/issues/2394)).
- `relish join` needs `--ca-fingerprint`; `--insecure-trust-first-ca` skips the pin and prints the offered fingerprint as a warning before the token is sent. It also writes `council.json` beside the node's identity, so keep the identity directory whole when you move it ([#2397](https://github.com/reliaburger/reliaburger/issues/2397), [#2410](https://github.com/reliaburger/reliaburger/issues/2410)).
- An image app's container and each sidecar get a limit of 4,096 processes and threads. Set `pids` (up to 32,768) on any app or sidecar that runs more, or it fails to fork ([#2386](https://github.com/reliaburger/reliaburger/issues/2386)).
- Rootful runc containers run with no-new-privileges under Docker's default seccomp filter, so an image that starts as a non-root user and relies on `sudo` or another set-uid binary must start as root instead ([#2402](https://github.com/reliaburger/reliaburger/issues/2402)).
- Council backups written before 0.3.4 don't restore: a backup's ciphertext is now stored as base64. Take new backups once the 0.3.4 cluster runs ([#2452](https://github.com/reliaburger/reliaburger/issues/2452)).
- A 0.3.3 Bun can't read `bun --compatibility`'s new `version` field, so a 0.3.3 node can't stage a 0.3.4 binary even apart from the format bump ([#2403](https://github.com/reliaburger/reliaburger/issues/2403)).
- Ingress passes apps the client's `Host`, not the instance's own address, plus `X-Forwarded-Host` and `X-Forwarded-Port`. An app that relied on seeing its own address as `Host` behaves differently ([#2404](https://github.com/reliaburger/reliaburger/issues/2404)).

### Added

- `relish images` has an UNPACKED column, showing what each image's unpacked copies take on the node that answered, and `relish wtf` has an `images` check that warns `image-collection-failing` when a node's image collection keeps failing or being refused ([#2524](https://github.com/reliaburger/reliaburger/issues/2524)).
- `relish council status` shows how many of the 65,536 retired node identities are used, and `relish wtf` warns `council-retired-identities-nearly-full` from 90% ([#2375](https://github.com/reliaburger/reliaburger/issues/2375)).
- `/v1/metrics/cluster` names a live node whose rollups have stopped reaching the council for five minutes as `NodeSilent`, with when its last rollup arrived ([#2536](https://github.com/reliaburger/reliaburger/issues/2536)).
- `relish upgrade start`, `plan` and `status` name the down nodes a cluster upgrade leaves out, and a finished run says how many of the cluster's nodes it covered ([#2417](https://github.com/reliaburger/reliaburger/issues/2417)).
- `relish secret encrypt` reads the value from `--value-file` or standard input, asking without echo at a terminal; the positional argument still works ([#2407](https://github.com/reliaburger/reliaburger/issues/2407)).
- A new `[images] max_files` setting (default 65,536). Hitting the file cap says so, naming the count and the setting, instead of reporting a byte quota ([#2431](https://github.com/reliaburger/reliaburger/issues/2431)).
- Images whose layers are zstd-compressed or uncompressed unpack; an unknown layer format fails with its media type ([#2465](https://github.com/reliaburger/reliaburger/issues/2465)).
- Three more fuzz targets cover batch submissions: the TOML manifest `relish batch submit` reads, `POST /v1/batch/array` and `POST /v1/batch` ([#1414](https://github.com/reliaburger/reliaburger/issues/1414)).

### Changed

- `relish apply`, `relish lint`, `relish scale` and scale proposals refuse more than 10,000 replicas, and an `[autoscale] max` above 10,000 ([#2368](https://github.com/reliaburger/reliaburger/issues/2368)).
- `[deploy] health_timeout` is at most a day and `drain_timeout` at most an hour. A duration in minutes or hours too large to represent is refused instead of panicking or wrapping, and a health wait, drain deadline or stop grace too large to add to the clock falls back to the longest value config accepts ([#2378](https://github.com/reliaburger/reliaburger/issues/2378), [#2480](https://github.com/reliaburger/reliaburger/issues/2480), [#2527](https://github.com/reliaburger/reliaburger/issues/2527)).
- `[health] path` must start with a single `/` and hold no whitespace or control character, and the probe URL is built so the path can't change the host. `metrics.path` also refuses `//` and control characters ([#2401](https://github.com/reliaburger/reliaburger/issues/2401)).
- `relish import` warns about every Kubernetes field it doesn't read, including a StatefulSet's `volumeClaimTemplates`, `volumeMounts`, `imagePullSecrets`, host namespaces, `startupProbe` and the hardening fields of `securityContext`, so `--strict` fails on them. Existing manifests may show more warnings than before ([#2461](https://github.com/reliaburger/reliaburger/issues/2461)).
- `relish wtf` and `relish agent diagnose` no longer suggest `relish pickle gc`, `relish dev shell` or `journalctl -u bun`, or tell you to drain a node ([#2468](https://github.com/reliaburger/reliaburger/issues/2468)).
- `relish logs` without `--tail` returns the newest 10,000 lines and warns when there were more; `--tail` is capped at 100,000. Metric, rollup and log queries have an 8-second limit and a row cap, and a refused query is a 400 asking for a narrower range ([#2382](https://github.com/reliaburger/reliaburger/issues/2382)).
- `/v1/metrics/cluster` reads the last hour by default, pages large answers instead of refusing them past 10,000 rows, and reports a refusing council member with its reason instead of as unresponsive ([#2451](https://github.com/reliaburger/reliaburger/issues/2451)).
- `GET /v1/logs/{app}/{namespace}?tail=N` returns the last N lines of each instance, each under its header, in a stable order, and a cluster log query asks at most 16 nodes at once ([#2453](https://github.com/reliaburger/reliaburger/issues/2453), [#2472](https://github.com/reliaburger/reliaburger/issues/2472)).
- An app's scraped metric with a name the node writes itself (`node_*`, `up` and so on) is stored as `exported_<name>` and can't raise the node's alerts, and `GET /v1/metrics/app` and the app charts match an app's series by its `app` label only, so one app can't show up in another's results. A firing alert whose metric stops reporting resolves after 10 evaluations, and at most 8 webhook deliveries run at once ([#2387](https://github.com/reliaburger/reliaburger/issues/2387)).
- `relish exec` returns the first 1 MiB of a long output followed by `[output cut at 1 MiB]`, instead of an error, and the output never takes more than about 2 MiB on the node's disk while the command runs ([#2392](https://github.com/reliaburger/reliaburger/issues/2392)).
- `relish apply` refuses an image whose layers use a compression no node can unpack, naming the layer's media type, before anything is scheduled ([#2528](https://github.com/reliaburger/reliaburger/issues/2528)).
- An image unpack is bounded at 16 GiB of file content, a million entries, and the image filesystem's free space less 1 GiB, and a failed unpack leaves no partial tree ([#2385](https://github.com/reliaburger/reliaburger/issues/2385)).
- Image layers stream to disk on both pull paths instead of sitting in memory. A slow layer fails only after 60 s with no bytes, resumes where the registry allows, and an image that can't fit under `[images] max_storage` is refused before any download ([#2424](https://github.com/reliaburger/reliaburger/issues/2424)).
- Unpacked image generations, their cached manifests and their pin metadata are collected when no container on the node uses them: hourly after a create from an image, or at once when the image filesystem is 95% full ([#2423](https://github.com/reliaburger/reliaburger/issues/2423)).
- Registry pushes honour a token's `[permission]` block: a token with a block may push only to `<namespace>/<app>` repositories whose app it grants `deploy` on, and a bare name needs a cluster-wide grant. Reads are unaffected ([#2398](https://github.com/reliaburger/reliaburger/issues/2398)).
- The registry refuses repository names and tags outside the OCI grammar with 400 `NAME_INVALID` or `TAG_INVALID` ([#2413](https://github.com/reliaburger/reliaburger/issues/2413)).
- A registry write queued behind four busy slots waits up to six minutes, longer than an upload may take, instead of failing with 429 after 60 seconds; heal copies between nodes have their own slots ([#2466](https://github.com/reliaburger/reliaburger/issues/2466)).
- Ingress: a request body that sends nothing for 30 s gets 408, and bodies being buffered share a 256 MiB budget (503 past it); `[ingress] max_request_body_bytes` and `request_body_budget_bytes` set both. A slow upload no longer holds a rollout's drain open ([#2381](https://github.com/reliaburger/reliaburger/issues/2381)).
- Ingress: the two listeners hold at most `[ingress] max_open_connections` (32,768) connections, and one client address gets at most `max_tls_handshakes_per_source` (16) TLS handshake slots. The ingress and DNS-over-TCP accept loops back off for 100 ms on EMFILE, ENFILE, ENOBUFS or ENOMEM instead of spinning ([#2383](https://github.com/reliaburger/reliaburger/issues/2383)).
- Ingress: the reachability probe counts any HTTP answer, a 5xx included, as reachable, so an app that answers 5xx at `/` stays routable, and a backend leaving or rejoining rotation is logged with the reason ([#2464](https://github.com/reliaburger/reliaburger/issues/2464)).
- DNS: an upstream resolver that times out is tried after the others for 10 s, one source address holds at most 16 of the node's 64 forward slots (and 16 of the 64 DNS-over-TCP connections), and positive external answers are cached for their TTL, at most 30 s and 1,024 entries ([#2384](https://github.com/reliaburger/reliaburger/issues/2384)).
- A namespace quota counts every app's running replicas, converged or not: a refused scale-up or an app that lost a node no longer frees its room for the next app, and a scale-up is checked only for what it adds ([#2462](https://github.com/reliaburger/reliaburger/issues/2462)).
- A placement pass never plans more than the council admits: past 4,096 decisions or 131,072 placements the rest wait for the next pass, two seconds later, instead of the whole pass being refused on every tick ([#2366](https://github.com/reliaburger/reliaburger/issues/2366)).
- An even council that must shrink removes a voter that is down before a live one ([#2374](https://github.com/reliaburger/reliaburger/issues/2374)).
- A committed batch costs each council member one fsync, not two: the committed pointer rides on the next append, with its own write after a second of quiet and on a clean stop. A crashed survivor's `relish council recover` may leave out its newest batch; a cleanly stopped one loses nothing ([#2437](https://github.com/reliaburger/reliaburger/issues/2437)).
- Job state can't grow past the bounds its snapshot decoder enforces: settling a deployment trims completed receipts, and admission refuses a run past 2,048 held arrays or a batch past 120 held batches ([#2365](https://github.com/reliaburger/reliaburger/issues/2365)).
- Finite batches (`relish batch FILE`) count against their jobs' namespace for retention, not `default`; the manual states the 65,536-chunk limit ([#2519](https://github.com/reliaburger/reliaburger/issues/2519)).
- `relish policy audit` judges a job by the image it declared, as it judges an app. A job pinned by tag and digest (`report:v1@sha256:…`) is judged by that whole reference, not by its tag alone ([#1322](https://github.com/reliaburger/reliaburger/issues/1322)).
- An app instance's restart backoff resets after ten minutes of running, as a sidecar's does, so old restarts no longer cost a five-minute wait ([#2373](https://github.com/reliaburger/reliaburger/issues/2373)).
- A node's deploy history keeps at most 1,000 apps, and deploy history and the dashboard's env page no longer show env values or inline config file content; peers still read history whole for a rollback ([#2400](https://github.com/reliaburger/reliaburger/issues/2400), [#2428](https://github.com/reliaburger/reliaburger/issues/2428)).
- The dashboard's live log view keeps the newest 2,000 lines and stops jumping to the bottom while you read back ([#2433](https://github.com/reliaburger/reliaburger/issues/2433)).
- The node relay answers within 30 seconds, body included, and refuses a followed event stream with 400 ([#2393](https://github.com/reliaburger/reliaburger/issues/2393)).
- Bun warns at start-up about other services listening inside `[network] port_range`, which the perimeter closes to non-members, and removes its perimeter tables on a graceful stop that stopped every workload ([#2479](https://github.com/reliaburger/reliaburger/issues/2479)).
- Bun exits non-zero when its agent loop panics or ends, so the service manager restarts it and the new Bun adopts the running workloads ([#2379](https://github.com/reliaburger/reliaburger/issues/2379)).
- GitOps refuses a commit that leaves no `.toml` file under the watched path while it owns resources, instead of removing all of them; commit an empty `.toml` to remove everything on purpose ([#2467](https://github.com/reliaburger/reliaburger/issues/2467)).
- `relish fault disk-io` throttles the whole disk when the volumes directory is on a partition (cgroup `io.max` refuses a partition with ENODEV), and refuses with a reason on Btrfs, overlayfs or tmpfs instead of guessing `8:0` ([#2463](https://github.com/reliaburger/reliaburger/issues/2463)).
- `relish test`: a status read that never answers costs one bounded wait (10 s at most) and is asked again, instead of spending the whole case ([#2128](https://github.com/reliaburger/reliaburger/issues/2128)).
- OS update staging refuses a release whose UKI is built for another architecture than the node's, before anything is written to the spare slot ([#2411](https://github.com/reliaburger/reliaburger/issues/2411)).
- An unclaimed appliance refuses a seed with more than 64 entries or more than 4 MiB unpacked, before holding it in memory ([#2391](https://github.com/reliaburger/reliaburger/issues/2391)).
- `relish netboot --stream-logs` and `relish machines logs` write lines from senders they don't serve to one `logs/unserved.log`, keep at most 64 log files open and stop each file at 64 MiB ([#2390](https://github.com/reliaburger/reliaburger/issues/2390)).
- Performance: council apply shares the big collections copy-on-write instead of copying the whole desired state for a placement pass, a job deployment or an approved proposal, and a placement pass checks every decision before writing any; one-field council reads such as `security_state()` no longer copy it either ([#2435](https://github.com/reliaburger/reliaburger/issues/2435), [#2436](https://github.com/reliaburger/reliaburger/issues/2436)).
- Performance: the leader publishes only the endpoint catalogue's changed services into the Raft log, not the whole catalogue on every health flip ([#2438](https://github.com/reliaburger/reliaburger/issues/2438)), and plans its placement pass after the tick's own catalogue and rollout writes, replanning up to three times a tick when another write lands first ([#2369](https://github.com/reliaburger/reliaburger/issues/2369)).
- Performance: admitting a job no longer copies the whole job state inside the Raft apply, and a waiting `relish apply` reads only its own deployment ([#2445](https://github.com/reliaburger/reliaburger/issues/2445)).
- Performance: a task-array run's template goes to a node once, without the program, arguments and environment derived from it, and sync requests are built outside the state lock; a new leader's first sync round is about 44% smaller (48.2 MB to 27.0 MB for 96 runs on 200 nodes), and cron expressions are parsed once per change, not every second ([#2444](https://github.com/reliaburger/reliaburger/issues/2444), [#2532](https://github.com/reliaburger/reliaburger/issues/2532)).
- Performance: a node measures its task-data size every 30 seconds, off the sync path, and its grant fence keeps only the chunks still in play ([#2429](https://github.com/reliaburger/reliaburger/issues/2429), [#2446](https://github.com/reliaburger/reliaburger/issues/2446)).
- Performance: API reads, the rollup worker, the report aggregator, the autoscaler and `relish top` no longer hold the metric, log or rollup store's lock through their queries, and the autoscaler sends one rollup query per metric series per tick, not one per app ([#2443](https://github.com/reliaburger/reliaburger/issues/2443), [#2449](https://github.com/reliaburger/reliaburger/issues/2449), [#2530](https://github.com/reliaburger/reliaburger/issues/2530)).
- Performance: a metrics query for a recent window reads only the Parquet files that overlap it, and a full metrics or log buffer sheds its oldest rows in constant time ([#2425](https://github.com/reliaburger/reliaburger/issues/2425), [#2450](https://github.com/reliaburger/reliaburger/issues/2450)).
- Performance: the scheduling pass looks up autoscale overrides in a map and checks daemon-set eligibility without copying the cluster cache ([#2458](https://github.com/reliaburger/reliaburger/issues/2458)); registry GC looks up blob holders once per sweep, and a push writes the image catalogue once, as compact JSON ([#2427](https://github.com/reliaburger/reliaburger/issues/2427)); each workload's owner process sleeps until something happens instead of waking 100 times a second ([#2447](https://github.com/reliaburger/reliaburger/issues/2447)).
- Performance: gossip republishes membership only when the table changed (a datagram that changes nothing cost 12.8 ms of the gossip task at 10,000 members, and now costs about 210 ns), and a node joining a large cluster pulls the membership in 512-entry pages, one per cycle: 20 exchanges at 10,000 members ([#2439](https://github.com/reliaburger/reliaburger/issues/2439), [#2442](https://github.com/reliaburger/reliaburger/issues/2442)).
- Performance: ingress probes run 32 at a time and take the routing table's write lock at most once per sweep, so backends on a node that lost power leave rotation in about three probe intervals ([#2448](https://github.com/reliaburger/reliaburger/issues/2448)).
- A container whose image is already unpacked no longer waits for another image's unpack, and different images unpack in parallel ([#2456](https://github.com/reliaburger/reliaburger/issues/2456)).
- CI: every third-party GitHub Action is pinned to a commit, with its version in a comment that Dependabot updates, and the toolchain action takes the compiler as its `toolchain:` input ([#2405](https://github.com/reliaburger/reliaburger/issues/2405)).
- CI: the fuzz nightly fuzzes the newest release train, like the macOS and mutants nightlies ([#2482](https://github.com/reliaburger/reliaburger/issues/2482)). `open_train.py` refuses to open a train while a schedule-only workflow in the tree is missing from `main`, and opens the gate PR as a draft, and `ignored-test evidence` fails a train's gate PR into `main` that's ready for review without the `release-gate` label ([#2481](https://github.com/reliaburger/reliaburger/issues/2481), [#2483](https://github.com/reliaburger/reliaburger/issues/2483)).
- CI: the appliance image builds and tests for changes to Bun, `relish os`, `relish image` and `os_release.py`, and `make test-ci-scripts` (so `make ci`) runs the appliance image's Python tests in `image/tests` ([#2484](https://github.com/reliaburger/reliaburger/issues/2484)).
- CI: job selection counts as code every file under `docs/` that a test reads or relish packs, so changes to the book, design docs, release log, `testing.md`, flakes register, qualification records and concept budget run the Rust suites ([#2485](https://github.com/reliaburger/reliaburger/issues/2485)). A change to the scheduler, the policy engine or their benchmarks runs `make bench`, which now also runs the ingress drain tracker's benchmark ([#2455](https://github.com/reliaburger/reliaburger/issues/2455), [#2493](https://github.com/reliaburger/reliaburger/issues/2493)).
- CI: merge groups and pull requests build the benchmarks with 16 codegen units for the workspace crate, taking about 12 minutes off the merge queue's slowest job, and the privileged Linux jobs return their root-built cache to the runner, so the Ubuntu 26.04 job's dependency cache saves on `main` again ([#1723](https://github.com/reliaburger/reliaburger/issues/1723)).
- CI: the coverage floor (`COVERAGE_MIN_LINES`) is 87.60%, up from 78.65%, one point under what the portable Linux runs measured on 26 and 27 November ([#2487](https://github.com/reliaburger/reliaburger/issues/2487)).
- CI: `build.yml` starts each Linux release `bun` it built and runs one app before uploading it (`scripts/release/smoke-release-bun.sh`) ([#2486](https://github.com/reliaburger/reliaburger/issues/2486)). A pull request into `main` fails `features.yml` while a feature row links an issue it would close ([#2492](https://github.com/reliaburger/reliaburger/issues/2492)). The flakes register check reads every row: a status other than Fixed, Not a defect, Infrastructure or Superseded must link an issue ([#2491](https://github.com/reliaburger/reliaburger/issues/2491)). `registry_durability` fails, rather than passes, when `RELIABURGER_CLUSTER_TESTS` is unset, and a CI-script test keeps early returns out of gated tests ([#2490](https://github.com/reliaburger/reliaburger/issues/2490)).
- The release profile runs on every minor release (and on a patch release that changes the job path or follows a throughput regression), not on every release ([#2488](https://github.com/reliaburger/reliaburger/issues/2488)), and `make test-hollow` has an owner and a cadence in `docs/testing.md`'s manual gates ([#2489](https://github.com/reliaburger/reliaburger/issues/2489)).
- The power-cut endurance harness prints no stray stderr on a VM's first start, times I6 from the start that booted, and records an unreachable writer as undecided rather than as lost data ([#2542](https://github.com/reliaburger/reliaburger/issues/2542)).
- Docs: the installer with no mode and the quickstart say how to netboot machines (`relish image download`, `relish netboot`) instead of calling it unbuilt ([#2495](https://github.com/reliaburger/reliaburger/issues/2495)); the quickstart quotes measured install times for Linux and for 0.3.3 on Apple silicon ([#2503](https://github.com/reliaburger/reliaburger/issues/2503)); the comparison pages say they describe 0.2.2, and the Kubernetes testing table is corrected ([#2496](https://github.com/reliaburger/reliaburger/issues/2496)).
- Docs: the feature status page's dashboard, workload identity, metrics, API tokens, timeline and cordon rows are corrected, and the page check refuses a review date older than the release and an open issue a row cites without linking it ([#2505](https://github.com/reliaburger/reliaburger/issues/2505)). The roadmap and whitepaper no longer defer sidecars and exec secret providers, both shipped in 0.2.4 ([#2502](https://github.com/reliaburger/reliaburger/issues/2502)). docs/README.md points an unknown job outcome at `relish batch replay` ([#2501](https://github.com/reliaburger/reliaburger/issues/2501)), and linux-servers.md and the whitepaper describe `relish inspect <app>` ([#2504](https://github.com/reliaburger/reliaburger/issues/2504)).
- Docs: every design doc opens with a Status, Reconciled against and Sketches header, and sketch listings say they aren't in the tree ([#2511](https://github.com/reliaburger/reliaburger/issues/2511), [#2513](https://github.com/reliaburger/reliaburger/issues/2513), [#2515](https://github.com/reliaburger/reliaburger/issues/2515)). The security design doc no longer describes the workload certificate grace period, multi-resolver egress DNS, `[cluster]` attestation keys, `[security.oidc]` or `relish ca revoke` as shipped, and gives the real procedure for expelling a node ([#2498](https://github.com/reliaburger/reliaburger/issues/2498), [#2517](https://github.com/reliaburger/reliaburger/issues/2517)). The registry design doc no longer presents the unbuilt build socket and `build_push_to` as security controls ([#2499](https://github.com/reliaburger/reliaburger/issues/2499)).
- Docs: the design docs match the code for the Onion eBPF attach points and `[ebpf]` keys ([#2514](https://github.com/reliaburger/reliaburger/issues/2514)), Smoker's `fault_connect_map` ([#2509](https://github.com/reliaburger/reliaburger/issues/2509)), the node `[ingress]` keys ([#2507](https://github.com/reliaburger/reliaburger/issues/2507)), the ingress 30 s upstream idle limit and forwarding headers ([#2516](https://github.com/reliaburger/reliaburger/issues/2516)), the dashboard's types, `--listen` and ingress keys ([#2508](https://github.com/reliaburger/reliaburger/issues/2508)), the scheduler's image locality and stability scores ([#2518](https://github.com/reliaburger/reliaburger/issues/2518)), the test harness and CI since 24 November ([#2494](https://github.com/reliaburger/reliaburger/issues/2494)), Bun's node-config keys, defaults and disk layouts ([#2506](https://github.com/reliaburger/reliaburger/issues/2506)), gossip's Raft and council types ([#2510](https://github.com/reliaburger/reliaburger/issues/2510)), and Mayo's 8 MiB and 20,000-sample scrape limits ([#2521](https://github.com/reliaburger/reliaburger/issues/2521)).
- Docs: the manual's node-config reference names every `node.toml` key with its default, including `[reconstruction]` and `[security] allow_insecure_cluster` ([#2497](https://github.com/reliaburger/reliaburger/issues/2497), [#2512](https://github.com/reliaburger/reliaburger/issues/2512)); it states the registry's push limits (512 MiB and 5 minutes per upload request, four concurrent writes) ([#2520](https://github.com/reliaburger/reliaburger/issues/2520)) and what stops after 60 s without a council leader ([#2500](https://github.com/reliaburger/reliaburger/issues/2500)).

### Fixed

- `relish` accepts only a cluster node's certificate as the API server, so a workload or ingress certificate under the same root no longer receives your token ([#2396](https://github.com/reliaburger/reliaburger/issues/2396)).
- A node with no council seat (every node past the council cap, and every joiner) takes Raft replication only from the council named in its join bundle, or from a voter that council vouches for. Before, any node certificate could feed it a fake council, tokens and CA included ([#2397](https://github.com/reliaburger/reliaburger/issues/2397)).
- A node with no council seat enforces a token's `[permission]` block on its API and its registry. It used to take the tokens from the leader's security view without their blocks, so a narrowed token could deploy and push anywhere through such a node ([#2538](https://github.com/reliaburger/reliaburger/issues/2538)).
- A recovery epoch claimed over gossip no longer fences a voter by itself: the node asks its own voters, and fences only if one of them serves the newer epoch, and a recovered council asks the voters it replaced, so two survivors recovered on the same epoch still find each other. A node with no council seat fetches its security view only from a council voter, over TLS bound to that voter, and gossip leader hints expire a minute after their leader stops re-advertising them, so a forged hint can't stall such a node for good ([#2406](https://github.com/reliaburger/reliaburger/issues/2406)).
- Image-signature chain checks require every issuer to be a CA ([#2409](https://github.com/reliaburger/reliaburger/issues/2409)).
- A followed log, the event stream, their WebSockets, apply and rollback progress and `relish scale`'s progress stream end within about 15 s of their token being revoked or expiring; the scale carries on ([#2399](https://github.com/reliaburger/reliaburger/issues/2399), [#2526](https://github.com/reliaburger/reliaburger/issues/2526)).
- Idle sockets can no longer keep node reports out of the leader. The reporting listener counted a connection before its TLS handshake, so anyone who could reach the reporting port could hold every slot with sockets that sent nothing, until the leader saw every node as stale, emptied the service catalogue and stopped scheduling. Connections that haven't delivered a whole report now have a budget of their own, capped per source address ([#2380](https://github.com/reliaburger/reliaburger/issues/2380)).
- The leader no longer refuses node reports in clusters of hundreds of nodes. Its reporting listener closed every connection past 16 and every report past a 16-deep queue, and its aggregator did work that grew with the square of the fleet, so 500 hollow nodes saw 17,223 reports refused. Excess senders now wait for a slot inside their deadlines, and the same run refuses none ([#1411](https://github.com/reliaburger/reliaburger/issues/1411), [#2440](https://github.com/reliaburger/reliaburger/issues/2440)).
- A `buildah` that hangs no longer stops a node from reporting: the report worker's start-up probe runs asynchronously with a two-second deadline ([#2459](https://github.com/reliaburger/reliaburger/issues/2459)).
- A node with more series than fit one 1 MiB report sends its minute in parts instead of silently dropping out of `/v1/metrics/cluster` ([#2426](https://github.com/reliaburger/reliaburger/issues/2426)).
- Per-app metrics name a node answer that reached the 10,000-row limit in a `Truncated` warning, which `relish metrics` prints, and the merge drops duplicate rows that weren't adjacent ([#2477](https://github.com/reliaburger/reliaburger/issues/2477)).
- Firing alerts survive a Bun restart (`alerts-firing.json` in the data directory), so their resolve is still sent ([#2478](https://github.com/reliaburger/reliaburger/issues/2478)).
- A log export that fails part-way keeps the files it already uploaded, so the next run resumes after them ([#2432](https://github.com/reliaburger/reliaburger/issues/2432)).
- A council member that needs a snapshot now catches up over a slow link: each snapshot chunk gets 10 s instead of openraft's 200 ms, carries 256 KiB instead of 3 MiB, and travels as base64 instead of a JSON number array ([#2367](https://github.com/reliaburger/reliaburger/issues/2367)).
- A follower far behind on large log entries catches up: AppendEntries batches stop at 4 MiB of entries, a frame over 48 MiB asks openraft for a smaller batch instead of looking like an unreachable peer, and a council write over 32 MiB of JSON is refused with a clear error before it reaches the log ([#2370](https://github.com/reliaburger/reliaburger/issues/2370)).
- Gossip drops any incarnation above `u64::MAX / 2` from the wire, and a refutation saturates instead of wrapping. One claim at `u64::MAX` used to pin a node Dead ([#2395](https://github.com/reliaburger/reliaburger/issues/2395)).
- A node back on a new IP under the same name is probed at its new address by every peer ([#2475](https://github.com/reliaburger/reliaburger/issues/2475)); a reaped gossip member leaves a tombstone, so a peer that missed its death can't bring it back ([#2474](https://github.com/reliaburger/reliaburger/issues/2474)); and a refutation, or a restarted node's return, goes out ahead of failure rumours at every hop, so after a correlated failure it reaches the cluster within the suspicion timeout ([#2441](https://github.com/reliaburger/reliaburger/issues/2441)).
- Apps that open IPv6 sockets and reach IPv4 through them (Java and .NET by default) reach services. connect6 rewrites a v4-mapped VIP (`::ffff:127.128.x.y`) as connect4 rewrites the VIP, with the same view-lease fence, Smoker faults and isolation; before, those connects got ECONNREFUSED ([#2460](https://github.com/reliaburger/reliaburger/issues/2460)).
- Ingress: a backend's refusal of a WebSocket upgrade (401, 403, 429 and so on) reaches the client with its status, headers and up to 64 KiB of body, instead of 502 ([#2470](https://github.com/reliaburger/reliaburger/issues/2470)); the HTTPS redirect names the HTTPS port when the `Host` named a port ([#2471](https://github.com/reliaburger/reliaburger/issues/2471)); and a drain on a failover candidate a request never tried no longer holds up or cancels that request ([#2469](https://github.com/reliaburger/reliaburger/issues/2469)).
- Ingress round-robin keeps its position when the routing table is rebuilt or a service's eBPF backend entry is rewritten, so a quiet route no longer sends everything to its first instance ([#2454](https://github.com/reliaburger/reliaburger/issues/2454)), and a full per-SNI certificate cache evicts hosts that lost their `tls = "cluster"` route, then the least recently used, instead of signing a new leaf on every handshake ([#2430](https://github.com/reliaburger/reliaburger/issues/2430)).
- Rootful runc containers run under Docker's default seccomp filter with no-new-privileges, masked `/proc` and `/sys` paths, and a cgroup namespace that shows a container only its own cgroup ([#2402](https://github.com/reliaburger/reliaburger/issues/2402)), with a default `pids` limit ([#2386](https://github.com/reliaburger/reliaburger/issues/2386)). The unpacked image store, the bundle directory and the volumes directory are `0710` root with container root's group, and sized volumes are mounted `nosuid,nodev`, so other local users on a node can't reach container files or set-uid binaries ([#2412](https://github.com/reliaburger/reliaburger/issues/2412)).
- A node keeps its container subnet when its hostname changes, so its running containers stay under Bun's control, and the first subnet chosen skips any that overlaps a host network ([#2420](https://github.com/reliaburger/reliaburger/issues/2420)).
- A workload certificate that expired while the council couldn't sign is renewed as soon as a leader answers again, without restarting the instance ([#2533](https://github.com/reliaburger/reliaburger/issues/2533)).
- Bun no longer exits at start-up when re-adopting a surviving instance takes over 10 s: it stops that instance and starts it again, and adopts the rest ([#2541](https://github.com/reliaburger/reliaburger/issues/2541)).
- The health tick's state sweep no longer starts every remaining runtime read at once after its one-second deadline ([#2457](https://github.com/reliaburger/reliaburger/issues/2457)).
- A build left `Running` for a day, because its runner was lost or its final state never reached Raft, is reported failed and pruned, and the final state write rides out a leader election ([#2376](https://github.com/reliaburger/reliaburger/issues/2376)).
- The autoscaler forgets an app that is deleted or stops autoscaling, so an app re-created under the same name doesn't inherit the old one's cooldown ([#2434](https://github.com/reliaburger/reliaburger/issues/2434)).
- The scheduler reserves memory only for the replicas it places, not every replica an app asks for ([#2368](https://github.com/reliaburger/reliaburger/issues/2368)), and no longer counts a reported instance's GPUs twice ([#2476](https://github.com/reliaburger/reliaburger/issues/2476); latent until GPU requests are allowed, [#1204](https://github.com/reliaburger/reliaburger/issues/1204)).
- A self-upgrade whose new version exits before it reads its config (a renamed key, a stricter check, a removed flag) reverts by itself after `max_boot_attempts` + 1 starts, instead of restarting for ever ([#2415](https://github.com/reliaburger/reliaburger/issues/2415)). A self-upgrade also asks the candidate binary its version and refuses one whose own version differs from its label ([#2403](https://github.com/reliaburger/reliaburger/issues/2403)).
- The cluster upgrade orchestrator bounds every node probe (5 s) and directive (150 s) and probes a group concurrently, so one node that accepts connections and never answers can't hang the run ([#2416](https://github.com/reliaburger/reliaburger/issues/2416)), and it no longer rewrites the whole run to Raft every 3 s once a node is healthy ([#2422](https://github.com/reliaburger/reliaburger/issues/2422)).
- Registry GC keeps the binary of an active (or paused) rolling upgrade; it was deleted an hour or two after upload, and every remaining node then failed its step ([#2419](https://github.com/reliaburger/reliaburger/issues/2419)).
- A digest-pinned image pushed to the cluster or served by the pull-through cache restarts from local disk without the council leader ([#2421](https://github.com/reliaburger/reliaburger/issues/2421)).
- A task array's run no longer fails as "no node can run it" when the only node that could run it misses one sync: a node whose syncs fail holds the run open for the silence timeout ([#2371](https://github.com/reliaburger/reliaburger/issues/2371)).
- A chunk report the leader can't accept no longer leaves a run `Running` for ever: the leader logs it, and after three ticks the chunks go back to the queue. A task whose runner panics is recorded as failed ([#2372](https://github.com/reliaburger/reliaburger/issues/2372)).
- A zero-filled tail after a power cut is treated as a torn tail, not corruption, in a task ledger ([#2377](https://github.com/reliaburger/reliaburger/issues/2377)) and in a task array's failure-output segment, where it had read as empty output for task 0 ([#2525](https://github.com/reliaburger/reliaburger/issues/2525)).
- `relish batch results` no longer lists workers that never ran a large array as unreachable ([#2473](https://github.com/reliaburger/reliaburger/issues/2473)).
- A volume-snapshot sweep no longer trusts an archive already at its key on size alone. On a `file://` destination it hashes the archive, and anything at the key that isn't the archive (cut short, or zeroed by a destination that lost data) is replaced and logged rather than counted as a backup or refused for ever ([#287](https://github.com/reliaburger/reliaburger/issues/287)).
- The GitOps webhook no longer clones the whole desired state or unseals its secret before checking a request's signature, so junk requests to the public endpoint stay cheap ([#2388](https://github.com/reliaburger/reliaburger/issues/2388)), and it refuses a signed delivery resent under a new delivery ID, on every node ([#2408](https://github.com/reliaburger/reliaburger/issues/2408)).
- A token-only GitOps repository URL (`https://TOKEN@host/...`) no longer puts the token in git's arguments or the clone's config, and an existing clone's config is cleaned on the next sync ([#2414](https://github.com/reliaburger/reliaburger/issues/2414)).
- OS update staging gives up on a download that stalls for 60 s, or a `systemd-sysupdate` that runs past 20 minutes, and reports the node `Failed` with the reason, instead of staying in `Staging` until Bun restarts ([#2418](https://github.com/reliaburger/reliaburger/issues/2418)).
- `relish netboot` gives a machine's install ticket only to the address that machine's DHCP request came from, and one ticket per machine, so another host on the LAN can't mark it installed or fill the ticket table ([#2389](https://github.com/reliaburger/reliaburger/issues/2389)).

### Known issues

- A blocking file close or read on a Tokio worker can hold up the runtime's timer while the disk's journal is busy, so a deadline-bounded agent-loop turn runs past its deadline. One turn in the release gate's 8-hour soak took 1,073 ms against the 1 s budget, on a host disk stall; the same code is in 0.3.3 ([#2565](https://github.com/reliaburger/reliaburger/issues/2565)).

## [0.3.3] - 2026-11-27

Loose ends before outside testers: the bugs they would see first, Buildah on the appliance, the appliance console, and fixes from the Wyse lab. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.3), [release log](docs/release-log.md#033-loose-ends-before-outside-testers).

### Upgrading

- 0.3.3 keeps 0.3.2's wire protocol (61) and state format (76), so a 0.3.2 cluster rolls onto it in place with `relish upgrade start v0.3.3` ([upgrading from 0.3.2](docs/releasing.md#upgrading-from-032)). A context saved by 0.3.2 or earlier lists only node 1; the appliance manual says how to add the others. An instance adopted across the in-place upgrade from 0.3.2 has no recorded host paths, so the restart re-check passes it over until it's next deployed ([#2335](https://github.com/reliaburger/reliaburger/issues/2335)).

### Added

- `relish os boot-logs` shows where each appliance sends its kernel and boot logs, and `--to <address>[:<port>]` or `--off` changes it on a claimed cluster, so turning them on or off no longer means editing a file on the node's EFI partition. It needs a cluster-wide admin token and is audited with the target. `--to` checks that the kernel really streams to the new target and warns with the netlog script's reason if it doesn't; a node that didn't answer is reported as "may not have changed"; a node whose bun predates the command says to upgrade it first; and relish, bun and the boot script read a target the same way, with no sign and no leading zeros ([#2149](https://github.com/reliaburger/reliaburger/issues/2149), [#2323](https://github.com/reliaburger/reliaburger/issues/2323)).
- `relish netboot --stream-logs=units` prints only the boot units' lines and kernel panics, leaving the kernel's other lines to `os/logs/<mac>.log`; `--stream-logs` alone still prints every line. The homepage's netboot demo uses it ([#2149](https://github.com/reliaburger/reliaburger/issues/2149)).
- A development quickstart (`--development-binaries`) can boot a locally built guest image named by `RELIABURGER_DEV_GUEST_IMAGE`, refused unless its digest matches `RELIABURGER_DEV_GUEST_IMAGE_SHA256`. Without `--development-binaries` the variables are refused, so a release quickstart always boots the signed release image ([#2346](https://github.com/reliaburger/reliaburger/issues/2346)).
- A `relish` context on a bare-metal or `relish setup --ssh` cluster lists every node, not only node 1. When the node it asked last doesn't accept a connection within 1.5 s, relish tries the others, says on stderr which it passed over and which answered, and remembers that one; when none answers, the error lists every endpoint and why. `relish mcp` falls over the same way to make or replace its read-only token. A context saved by 0.3.2 or earlier still loads and lists only node 1 ([#2241](https://github.com/reliaburger/reliaburger/issues/2241), [#2304](https://github.com/reliaburger/reliaburger/issues/2304)).
- `relish apps NAME` lists each instance's sidecars under it, with their state (`starting` while their app starts, then `running`, `backoff`, `restarting` or `stopped`) and how often each has restarted on its own, and `-o json` carries them on each instance as `sidecars`. They used to show up only as Restart events ([#1315](https://github.com/reliaburger/reliaburger/issues/1315), [#2336](https://github.com/reliaburger/reliaburger/issues/2336)).
- The appliance's console on tty1 is a read-only dashboard: tabs for status (with `relish status`'s lines and `wtf`'s counts), metrics with a short history, this node's workloads, gossip and Raft with each node's lag, versions, and the journal of `reliaburger` and `reliaburger-boot-check`. Keys `1` to `6` and the arrows move between tabs; nothing on it changes the node. It reads bun as a new read-only principal, `__console`, whose token every node derives from the cluster's master key, so there's no token to make. While bun doesn't answer it shows the screen it always had, and an unclaimed machine's claim key also appears in large letters. `bun appliance console` loses `--tty` and draws on its controlling terminal, so it also runs over `ssh -t` ([#2150](https://github.com/reliaburger/reliaburger/issues/2150)).
- The appliance console's hidden `7` tab is a game with one invader for each running app instance on the node. With `[appliance] console_chaos = true`, a hit kills that instance as an ordinary Smoker fault injected by `__console`, under the node's fault policy and Smoker's rails. The setting is the council's and is off by default: `relish os settings` shows it, and `relish os settings --set FILE` changes it, for an unscoped cluster admin only, audited as `os.settings_set` ([#2151](https://github.com/reliaburger/reliaburger/issues/2151)).
- `relish apply --wait` returns once every app in the file runs its replicas, passes its health checks and has finished rolling out, printing each step (placed, pulling, waiting for the health check, ready). `--timeout` bounds it (5 minutes by default); when it runs out, `apply` names each app that isn't ready and why, and exits 1, while a failed apply exits 3, 4 or 5. With `-o json` it answers in the `relish.agent/v1` envelope. A daemon set or an autoscaled app counts the replicas the scheduler placed ([#2240](https://github.com/reliaburger/reliaburger/issues/2240)).
- `GET /v1/apps/{app}/{namespace}/spec` reads one app's spec back: the one the cluster runs, and the one declared where they differ, with every env value, config file content and recognisable secret (including the value after a flag like `--password`, and a token in a health check or ingress path) left out and each redacted field named. A controller uses it to see an app's image and resources, and `relish tui`'s Config tab now shows it instead of saying the API doesn't expose it. It's a new read, so the wire protocol stays at 61; a follower whose leader still runs 0.3.2 answers 404, saying the leader may run an older release, until the leader is upgraded ([#1322](https://github.com/reliaburger/reliaburger/issues/1322)).

### Changed

- `relish apply`, `POST /v1/apply` and a GitOps sync refuse a spec in which an env value, an inline config file's content, or a word of a command, argument list, script or `pre_stop` (in the app, an init container or a sidecar) is exactly `[redacted]`, the placeholder the spec read writes in place of a secret. Applied, it would have replaced the real value with that text. The error names the field: `app web: env DB_PASSWORD is the redaction placeholder "[redacted]"; supply the real value` ([#2296](https://github.com/reliaburger/reliaburger/issues/2296)).
- The batch-jobs manual opens its host commands section with what a Linux node needs first: mount isolation is on by default, including on nodes `relish setup --ssh` installs, and no host workload runs under it yet, so set `mount_isolation = false` and allowlist the binary, or give the job an image. Running host workloads under mount isolation stays open as [#714](https://github.com/reliaburger/reliaburger/issues/714).
- On Linux with glibc, Bun calls `malloc_trim(0)` on its blocking pool every ten minutes, so its resident memory follows what it holds instead of climbing with the free memory glibc keeps. Under hours of load that kept memory had looked like a leak in `relish nodes`, `relish top` and `top`. A trim that takes 100 ms or more is logged, timed from when the trim starts rather than from when it queued for a blocking thread. macOS builds are unchanged ([#1936](https://github.com/reliaburger/reliaburger/issues/1936), [#2323](https://github.com/reliaburger/reliaburger/issues/2323)).
- The appliance image has Buildah, so `relish build` and the five-minute tour's burger build on a cluster of appliances. Its storage is on the data partition, where Btrfs reflinks the `vfs` driver's layer copies; the image adds `netavark` and `gpg` for it, drops Buildah's 97 MB of test helpers, and grows each `/usr` slot by 54 MB (667 MB to 721 MB of 1,100 MB on x86-64). A multi-platform build can't emulate the other architecture's `RUN` steps on an appliance, so cross-compile or name one `platform`. With no node able to build, the refusal no longer says appliances never can ([#2144](https://github.com/reliaburger/reliaburger/issues/2144)).
- Policy expressions nested more than 32 deep are refused before they're parsed, and `relish apply` checks the admin permission for policy tables before compiling them.
- `relish policy audit` documents what it judges of a job: the definition the cluster keeps, so a one-off job counts while a run refers to it and drops out once its last run is pruned, when it can't run again; and a job pinned by tag and digest is judged by its tag, until the cluster keeps a declared job spec as it does for apps. Tests now cover the audit's job path ([#1322](https://github.com/reliaburger/reliaburger/issues/1322)).
- Apps get first claim on a node's room over batch work. When an app is refused on a node full of job executors and would fit without them, the node holds the room for it: idle executors retire, busy ones retire after their command, and no queued attempt takes it, for up to 60 s and then a 5-minute cooldown. The leader keeps the replica there, and when every node is full of job work it places the app where jobs make the most room. A capacity refusal retries every 5 s while jobs make room and backs off to at most 30 s otherwise, not 300 s. Nothing running is stopped ([#1967](https://github.com/reliaburger/reliaburger/issues/1967)).
- A node that refuses an app's runtime knobs names every knob it refuses, not only the first ([#1316](https://github.com/reliaburger/reliaburger/issues/1316)).
- On Linux, setup, `relish local start` and `relish dev create` refuse QEMU 10.2 or later while io_uring is open to ordinary users. QEMU then aborts under Lima's `user-v2` network (`net_fill_rstate: Assertion 'size == 0' failed`). The message gives the fix, `sudo sysctl -w kernel.io_uring_disabled=1` ([#1495](https://github.com/reliaburger/reliaburger/issues/1495)).
- The quickstart's boot-silence watchdog starts its clock when Lima's host agent boots the VM, not when `limactl start` runs, and gives the console 30 s instead of 60, so a VM that hangs before userspace is restarted about 30 s sooner and a slow disk no longer eats into a healthy boot's time. When it restarts a VM, the note reads "restarted a VM whose console went silent", since the stock image's first-boot network stall trips it on a VM that did boot, and the quickstart guide gives the stock image's real boot times ([#2229](https://github.com/reliaburger/reliaburger/issues/2229), [#2346](https://github.com/reliaburger/reliaburger/issues/2346)).
- The process runtime's owner record keeps only variable names once a launch retires, as runc's journal does; this applies to launches started on 0.3.3.
- The appliance manual and the book describe the two-try fallback, and the Wyse 3040 record has the S6 go/no-go section ([#407](https://github.com/reliaburger/reliaburger/issues/407)).
- CI: the merge queue no longer runs portable macOS. A new nightly workflow, `macos-nightly.yml`, runs it on the newest release train. The release gate PR, the push to `main` and the candidate build still require it.
- CI: cargo-fuzz no longer runs on pull requests, only nightly and by hand.
- CI: draft pull requests, and pull requests from `0-4-0/` branches, run only select jobs, CI policy and lint. Marking a draft ready for review runs the full set.
- CI: mutation testing no longer runs on pull requests. It runs nightly on the newest release train (else `main`), on the lines that changed under `src/` in the last day ([#1723](https://github.com/reliaburger/reliaburger/issues/1723)).
- CI: the Ubuntu 26.04 privileged Linux job is required again, now that it no longer times out ([#1943](https://github.com/reliaburger/reliaburger/issues/1943)).
- `scripts/release/open_train.py` opens a release train in one step: the branch, the merge-queue ruleset entry, the milestone and the gate PR ([#1053](https://github.com/reliaburger/reliaburger/issues/1053)).

### Fixed

- A node checks an app's runtime knobs and host-path sources again each time one of its instances restarts. A restart builds the container from what the deploy approved, so a node restarted with a shorter `[runtime]` or `[storage] allowed_host_paths` list in `node.toml` brought crashed containers back with what it no longer allowed. Now the restart is refused, the instance is `Failed` with the refusal as its reason in `relish apps` and `relish wtf`, and it isn't retried. A `make test-linux` test starts a real runc container with a capability, a network and an IPC sysctl and `/dev/fuse`, and checks each from inside it. The check asks about the host paths the restarting instance itself mounts, so an old instance mid-rollout and one adopted after a Bun restart are both checked. A sidecar that crashes on its own is checked too: a refused one isn't started again, and `relish apps`, the events and a new `relish wtf` warning, `sidecar-refused`, show why, while its app keeps running until its own next restart, which is refused. The check gives up after `[runtime] stop_confirmation_timeout_secs` and retries, so a hung NFS source no longer blocks the instance's stops or piles up threads ([#1316](https://github.com/reliaburger/reliaburger/issues/1316), [#2335](https://github.com/reliaburger/reliaburger/issues/2335)).
- A Bun restart or self-upgrade adopts running sidecars with their app instead of restarting them. Sidecars had no adoption records, so every Bun restart killed them and started them again about a second later. Each now has a record of its own, checked against the runtime like an app's, and it keeps the sidecar's restart count and the rest of its crash-loop backoff, so a Bun restart no longer resets the count to 0 or starts a sidecar in backoff at once ([#1315](https://github.com/reliaburger/reliaburger/issues/1315), [#2336](https://github.com/reliaburger/reliaburger/issues/2336)).
- A Bun restart or self-upgrade no longer kills apps that use `PROVIDER[...]` secrets, or their sidecars. With the process runtime, such an app no longer stops the new Bun starting, which made a self-upgrade revert ([#2334](https://github.com/reliaburger/reliaburger/issues/2334)).
- Bun removes an app's empty cgroup, and its namespace's, once the last workload there has gone, so `relish test` runs no longer leave `rbtest-*` namespace cgroups behind ([#2324](https://github.com/reliaburger/reliaburger/issues/2324)).
- A quickstart VM no longer upgrades itself or restarts Bun without warning. Ubuntu's `apt-daily` timers and unattended-upgrades are masked in the guest image and at first boot, which covers stock and older guest images too, and needrestart, where installed, only lists what it would restart. The guest image build fails if needrestart is installed without that list-only setting. An automatic libc upgrade had restarted Bun mid-run. Security updates arrive with releases, in each release's guest image ([#2274](https://github.com/reliaburger/reliaburger/issues/2274), [#407](https://github.com/reliaburger/reliaburger/issues/407)).
- A batch attempt no longer becomes Unknown, needing a replay, when one exit check misses the process owner's 2 s request timeout on a loaded node. The check asks again, and the attempt becomes Unknown only after 60 s of unanswered checks, with that in the reason. ([#2288](https://github.com/reliaburger/reliaburger/issues/2288)).
- `node_pressure` no longer stays unavailable when Bun starts before systemd enables the cpu and memory cgroup controllers at the root. Bun prepares `/sys/fs/cgroup/reliaburger-chaos` again before each pressure fault, enabling the two controllers in the parent when it offers them. `/v1/capabilities` only checks: it changes nothing on the host, and says what's missing ([#2242](https://github.com/reliaburger/reliaburger/issues/2242), [#2323](https://github.com/reliaburger/reliaburger/issues/2323)).
- `make ci` no longer times out on a machine whose `relish` context names a cluster that's switched off. The examples dry-run test, and the other tests that run `relish` with no cluster of their own, read the developer's context and waited about 4 s per command for it; they now give each `relish` an empty `RELIABURGER_HOME` and drop the endpoint, token and CA variables ([#2290](https://github.com/reliaburger/reliaburger/issues/2290)).
- A token scoped to some namespaces no longer misses its own events on a busy cluster. `GET /v1/events` took the newest `limit` of every node's events merged and only then kept the token's, so another namespace's traffic on one node could push the rest out. Each node's events are now trimmed to the token's scope before the merge ([#1322](https://github.com/reliaburger/reliaburger/issues/1322)).
- `relish apply --wait` works against a cluster whose leader still runs 0.3.2, as it does for most of a rolling `relish upgrade`. A follower passes the old leader's 404 for the rollouts read on as a 404 instead of a 503, and `relish` treats a failed rollouts read as none rather than as a failed look, so the wait no longer times out with no progress. With no rollouts read it counts only the instances running the applied image, so an image update isn't ready while the old version serves, and where it can't tell images apart it warns once that it counts running replicas only ([#2302](https://github.com/reliaburger/reliaburger/issues/2302)).
- `relish token create` refuses the first API token on a plaintext cluster with no master key, which would lock its nodes out with 401; the error names `[security] master_key_path`, and relish prints the cluster's sentence rather than its JSON ([#1248](https://github.com/reliaburger/reliaburger/issues/1248)).
- OS updates on the appliance fall back when the new version never gets a network address, and a broken update now falls back on a Wyse 3040 in a time modelled at about 8½ minutes (two tries, each healthy within 150 s of boot) ([#2245](https://github.com/reliaburger/reliaburger/issues/2245)).
- `allow_from` takes effect on the target's own node as soon as the service catalogue arrives when a caller is removed, as on every other node. That node had kept its local list until the rollout's new instance registered; it now admits only the callers both lists admit, so a removal is immediate and an addition still waits for the rollout ([#2223](https://github.com/reliaburger/reliaburger/issues/2223)).
- `relish apply --dry-run` shows an app a controller owns as owned and skipped (`!`), not as an update, and `/v1/apps` names each app's `owner` ([#1322](https://github.com/reliaburger/reliaburger/issues/1322)).
- A process workload's owner answers every waiting client each turn, up to 32 or 250 ms, instead of one, so a loaded node no longer reports a running workload's pid as unknown, and a backlog of slow clients can't hold off a SIGKILL or the workload's exit for seconds ([#2236](https://github.com/reliaburger/reliaburger/issues/2236), [#2304](https://github.com/reliaburger/reliaburger/issues/2304)).
- A stop asks the process runtime again when its owner doesn't answer in time, instead of failing, so a long disk stall no longer fails stops; a kill nobody answers ends the stop unconfirmed ([#1902](https://github.com/reliaburger/reliaburger/issues/1902)).
- An exec into a runc container (`relish exec`, a pre-stop hook) no longer fails with "process owner request timed out" on a busy node: when the launcher's owner answers late, Bun asks again for up to 30 s instead of refusing the exec ([#2305](https://github.com/reliaburger/reliaburger/issues/2305)).
- A stop's seal no longer fails, or leaves the instance for recovery, when the container launcher's process owner answers a role check late, whether the first or one during the drain. It asks again within the seal's own deadline; an owner that has died still refuses at once. A stop or kill also asks again for the launcher's state when `stop_confirmation_timeout_secs` leaves room for it (not at the default 10 s) ([#2320](https://github.com/reliaburger/reliaburger/issues/2320), [#2328](https://github.com/reliaburger/reliaburger/issues/2328)).
- Two quick Smoker kills of a two-replica app can no longer take the last replica. A killed instance reads `running` until its node's sweep notices it has gone, so a kill now stays on `relish fault list` for 10 s and counts against the replica rail meanwhile ([#2151](https://github.com/reliaburger/reliaburger/issues/2151)).
- `relish netboot --stream-logs` and `relish machines logs` flush each line to the machine's log file as they print it, so a printed line is always on disk.
- `relish apply --wait` exits 4, with `lease_held` and the holder in `-o json`, when another holder's lease refuses the apply, as its exit table says; it had exited 5 as a plain conflict.

### Known issues

- [#2128](https://github.com/reliaburger/reliaburger/issues/2128): one registry deploy case stalled for five minutes after an injected disk fault in 0.3.0's gate. It didn't recur in 0.3.1's, 0.3.2's or 0.3.3's gates, and the cause isn't proven.
- The Wyse lab hasn't run on 0.3.3: the release went out before it, and the lab runs on the released artefacts ([#407](https://github.com/reliaburger/reliaburger/issues/407)).

## [0.3.2] - 2026-11-23

Fixes from the Wyse 3040 lab that need a new appliance image. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.2), [release log](docs/release-log.md#032-wyse-lab-fixes).

### Upgrading

- 0.3.2 moves the wire protocol from 60 to 61, because an apply error now carries its real status instead of 500 ([#2157](https://github.com/reliaburger/reliaburger/issues/2157)). Start a fresh 0.3.2 cluster: 0.3.1 and 0.3.2 nodes refuse each other, so there's no rolling upgrade ([compatibility before 1.0.0](docs/releasing.md#compatibility-before-100)).

### Added

- `relish netboot --stream-logs` shows an appliance's kernel and boot logs as it installs and boots, so a machine with no serial port can be watched from the terminal, and `relish machines logs` listens for them on its own. Off by default, because the logs cross the LAN in cleartext ([#2149](https://github.com/reliaburger/reliaburger/issues/2149)).
- `relish tui` has a node page showing what runs on a node and what maintenance would affect ([#2170](https://github.com/reliaburger/reliaburger/issues/2170)), and an app can be scaled from the terminal UI and from `relish` ([#2176](https://github.com/reliaburger/reliaburger/issues/2176)).

### Fixed

- Containers on a node where nothing publishes a port can reach services on other nodes. The node's masquerade rule was created only with the first published port, so a node running only workers or jobs sent their calls out with container source addresses, and they timed out. Network setup now creates it for every container ([#2219](https://github.com/reliaburger/reliaburger/issues/2219)).
- `relish test`'s firewall cases test what `allow_from` does: callers from another namespace, named as `namespace/app`. They put every app in one namespace, where `allow_from` doesn't apply, so on a cluster with eBPF they failed although the firewall worked. A fourth case checks that callers in the target's own namespace aren't restricted, and the case that widens `allow_from` waits until the target's rollout brings the new rule ([#2206](https://github.com/reliaburger/reliaburger/issues/2206)).
- `allow_from` admits listed callers on every node, not only on the node running the target. Each caller's node enforces the list, but only the target's own node knew it, so a listed caller anywhere else was refused (`Operation not permitted`) for as long as it ran. The leader now puts each service's `allow_from` in the service catalogue, which every node fetches every 2 s, and `relish test` has a case with the callers on another node ([#2216](https://github.com/reliaburger/reliaburger/issues/2216)).
- `relish wtf` calls a crash loop only when one instance restarts three times in 15 minutes. Three replicas that restarted once each were a critical `crashloop` for 15 minutes, and the instance a restart named was never read ([#2197](https://github.com/reliaburger/reliaburger/issues/2197)).
- `relish nodes` no longer reports a healthy node as not answering every so often: the alert check releases the metrics store's lock before its query, so the node summary doesn't wait seconds behind it ([#2215](https://github.com/reliaburger/reliaburger/issues/2215)).
- `url` 2.5.9, for RUSTSEC-2026-0592 ([#2213](https://github.com/reliaburger/reliaburger/issues/2213)).

### Known issues

- [#2128](https://github.com/reliaburger/reliaburger/issues/2128): one registry deploy case stalled for five minutes after an injected disk fault in 0.3.0's gate. It didn't recur in 0.3.1's or 0.3.2's gates; 0.3.2 logs what the stalled helper is doing if it happens again, and the cause isn't proven.

## [0.3.1] - 2026-11-21

Fixes from 0.3.0's gate and the first Wyse lab, and a terminal UI you can act from. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.1), [release log](docs/release-log.md#031-gate-follow-ups).

### Upgrading

- 0.3.1 keeps 0.3.0's formats (protocol 60, state 76), so a 0.3.0 cluster rolls onto it node by node.
- `relish wtf` prints a compact table by default; `--short` gives only the counts and what isn't OK, and `--explain` says what each check tests. `-o json` is unchanged ([#2180](https://github.com/reliaburger/reliaburger/issues/2180)).
- The built-in `cpu_idle` alert is gone: it fired on idle nodes and marked a healthy cluster DEGRADED. Four node alerts remain, all for high load ([#2171](https://github.com/reliaburger/reliaburger/issues/2171)).

### Added

- `relish tui`: `/` searches the Logs and Metrics tabs and the logs view, highlighting what matches ([#2174](https://github.com/reliaburger/reliaburger/issues/2174)); `k` kills a selected instance after a y/N question, through Smoker's audited kill fault ([#2175](https://github.com/reliaburger/reliaburger/issues/2175)); the nodes view has `relish nodes`' VERSION, CPU, MEM, DISK and ALLOCATED columns ([#2168](https://github.com/reliaburger/reliaburger/issues/2168)); the app detail view shows each instance's image ([#2167](https://github.com/reliaburger/reliaburger/issues/2167)); and Left and Right switch its tabs ([#2169](https://github.com/reliaburger/reliaburger/issues/2169)).
- `relish netboot` puts the local time on every log line ([#2159](https://github.com/reliaburger/reliaburger/issues/2159)).

### Fixed

- `relish apply` says an image isn't in the cluster's registry and how to build or push it, instead of blaming Docker Hub ([#2145](https://github.com/reliaburger/reliaburger/issues/2145)).
- `relish machines claim` waits until the claimed nodes answer before it returns ([#2146](https://github.com/reliaburger/reliaburger/issues/2146)), and a relish context whose files are gone is named in the error and replaced by a new cluster ([#2162](https://github.com/reliaburger/reliaburger/issues/2162)).
- `relish wtf` no longer calls Pickle degraded on a one-node cluster ([#2147](https://github.com/reliaburger/reliaburger/issues/2147)), and `relish nodes` keeps listing a node that shut down cleanly as `left` ([#2164](https://github.com/reliaburger/reliaburger/issues/2164)).
- Node shutdown runs each app's `pre_stop` and stop grace ([#2118](https://github.com/reliaburger/reliaburger/issues/2118)); an OS rollout keeps host-path apps with their data and shows its cordons ([#2119](https://github.com/reliaburger/reliaburger/issues/2119), [#2120](https://github.com/reliaburger/reliaburger/issues/2120)).
- Bun collects a state read that outlived its 1 s sweep instead of queuing a new one behind it, so a crashed container is still seen and restarted on a slow disk ([#2085](https://github.com/reliaburger/reliaburger/issues/2085)).
- Smoker's pause on a runc app freezes the workload, not its launcher ([#2079](https://github.com/reliaburger/reliaburger/issues/2079)).
- An ingress Host header is routed only when its port is digits, and `relish netboot` escapes a TFTP client's error text in its log.
- An exec into a workload has its own deadline inside the client's, so a hung one fails naming the app and the node.

### Known issues

- [#2197](https://github.com/reliaburger/reliaburger/issues/2197): `relish wtf` counts a crash loop per app, so three replicas that each restarted once show as a critical `crashloop` for 15 minutes. Fixed on the 0.3.2 train.
- [#2128](https://github.com/reliaburger/reliaburger/issues/2128): one registry deploy case stalled for five minutes after an injected disk fault in 0.3.0's gate. Two possible causes are fixed in this release, but the cause isn't proven.

## [0.3.0] - 2026-11-20

"Bare metal in an hour": blank machines boot our appliance OS over the network, join a cluster when you claim them, and take signed OS updates one node at a time. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.0), [release log](docs/release-log.md#030-bare-metal-in-an-hour).

### Upgrading

- A 0.2.8 cluster can't roll onto 0.3.0: start a fresh cluster. The protocol moves from 58 to 60 and the state format from 74 to 76 ([upgrading from 0.2.8](docs/releasing.md#upgrading-from-028)).
- The root CA is offline. `relish init` writes the root's private key only into the backup you name with `--root-backup`, and without a terminal it needs `--passphrase-file` or `--recipient` too ([#709](https://github.com/reliaburger/reliaburger/issues/709)).
- `relish ca backup` now only re-seals such a backup (`--from`). Keep the backup off the cluster: it's the only copy of the root's key ([#709](https://github.com/reliaburger/reliaburger/issues/709)).

- Appliance clusters start with five council voters, and spare nodes join as Raft learners up to the council cap ([#496](https://github.com/reliaburger/reliaburger/pull/496), [#1469](https://github.com/reliaburger/reliaburger/pull/1469)).
- A memory request no longer sets `memory.high`, and runc refuses a memory limit below runc init's footprint (about 16 MiB on runc 1.4) with a message saying why ([#1955](https://github.com/reliaburger/reliaburger/issues/1955), [#1959](https://github.com/reliaburger/reliaburger/issues/1959)).

### Added

- The appliance OS: our own image on Ubuntu 26.04 with no SSH server, built weekly, signed, and published on an OS channel ([#401](https://github.com/reliaburger/reliaburger/issues/401)). Its A/B updates boot the new version on trial and fall back to the old one by themselves if it doesn't come up ([#406](https://github.com/reliaburger/reliaburger/issues/406)).
- `relish os` rolls an OS version across the cluster one node at a time, workers first and the leader last, moving each node's workloads off before it reboots. `relish os status`, `resume` and `abort` follow and steer it ([#406](https://github.com/reliaburger/reliaburger/issues/406)).
- `relish image download`, `write` and `seed`, and `relish cluster create --bare-metal`, which makes a cluster from blank appliances and confirms the root CA backup before it keeps anything ([#403](https://github.com/reliaburger/reliaburger/issues/403)).
- `relish netboot` installs appliances over the network: ProxyDHCP, TFTP and HTTP from a laptop, macOS included, asking before it wipes a disk that's in use. `--reinstall` reinstalls a machine that already runs Reliaburger ([#404](https://github.com/reliaburger/reliaburger/issues/404)).
- `relish machines` lists unclaimed appliances on the LAN, and `relish machines claim` compares each one's claim key with its console, then sends it a seed ([#405](https://github.com/reliaburger/reliaburger/issues/405)).
- Bun's appliance seed mode (`bun --appliance`) ([#402](https://github.com/reliaburger/reliaburger/issues/402)).
- `relish join-token list` and `revoke` ([#1918](https://github.com/reliaburger/reliaburger/pull/1918), [#1977](https://github.com/reliaburger/reliaburger/pull/1977)).
- JSON and YAML output for every appliance command, and `-o json` everywhere else too ([#1709](https://github.com/reliaburger/reliaburger/issues/1709), [#2025](https://github.com/reliaburger/reliaburger/pull/2025)).
- OIDC signing-key rotation, with an overlap window for workload tokens ([#709](https://github.com/reliaburger/reliaburger/issues/709)).
- Ingress: a route's TLS mode picks its certificate per SNI host, and a drained WebSocket closes with 1001 and carries the HTTP proxy's headers ([#2028](https://github.com/reliaburger/reliaburger/pull/2028), [#369](https://github.com/reliaburger/reliaburger/issues/369)).
- `relish wtf` reports the council's backups, and the last usable admin token can't be revoked ([#2030](https://github.com/reliaburger/reliaburger/pull/2030)).
- The soak gates its API read, API write, rolling-update and app-start SLOs, and checks that every task-array chunk completes exactly once ([#1405](https://github.com/reliaburger/reliaburger/issues/1405), [#1415](https://github.com/reliaburger/reliaburger/issues/1415)).

### Changed

- The quickstart guest moves to Ubuntu 26.04.
- `relish status` exits 3 when the cluster doesn't answer ([#2025](https://github.com/reliaburger/reliaburger/pull/2025)).
- The API takes tokens issued for its own audience only ([#2022](https://github.com/reliaburger/reliaburger/pull/2022)).
- Published ports are held to the cluster's perimeter, and the port map covers local destinations only ([#2026](https://github.com/reliaburger/reliaburger/pull/2026)).
- On boot, Bun waits up to 30 s for the clock before it starts ([#2037](https://github.com/reliaburger/reliaburger/pull/2037)).

### Fixed

- A disk-pressured voter on a full council is replaced, and a replaced voter coming back no longer forces an election ([#1523](https://github.com/reliaburger/reliaburger/issues/1523), [#1524](https://github.com/reliaburger/reliaburger/issues/1524)).
- A stopping Bun no longer launches new job attempts ([#1965](https://github.com/reliaburger/reliaburger/issues/1965)).
- Shared-runc executors start on Ubuntu 26.04: runc 1.4's init was OOM-killed in the helper's 8 MiB ([#1957](https://github.com/reliaburger/reliaburger/issues/1957)).
- A half-written instance record from a power cut no longer fails the node's startup ([#1852](https://github.com/reliaburger/reliaburger/issues/1852)).
- Secret providers are asked again after a brief outage, and only typed references are resolved ([#1308](https://github.com/reliaburger/reliaburger/issues/1308)).
- A join seed sent again gets a fresh join token ([#2002](https://github.com/reliaburger/reliaburger/issues/2002)).
- About 60 fixes from the 16 and 17 November codebase review: council and Raft durability, gossip freshness, council membership on the Raft port, leader forwards with deadlines, layer whiteouts and volume paths resolved by descriptor, ingress HTTP/2 authority, and relish's handling of untrusted text. Each is in the [release's pull requests](https://github.com/reliaburger/reliaburger/pull/490).

### Known issues

- The Raft snapshot, `snapshot.redb`, is stored in plaintext. Only the Raft log is encrypted at rest ([#1775](https://github.com/reliaburger/reliaburger/issues/1775)).
- Node shutdown, which every OS update goes through, skips each app's `pre_stop` hook and gives it 5 s instead of its `stop_grace` ([#2118](https://github.com/reliaburger/reliaburger/issues/2118)).
- An OS rollout moves apps that keep data in a host path away from it, and `relish status` and `relish nodes` don't show its cordons ([#2120](https://github.com/reliaburger/reliaburger/issues/2120), [#2119](https://github.com/reliaburger/reliaburger/issues/2119)).
- A Smoker `pause` of a runc app stops its launcher, not the app ([#2079](https://github.com/reliaburger/reliaburger/issues/2079)).
- In the release gate's 8-hour final, one catalogue deploy from the cluster registry stalled for its whole 5-minute deadline right after an injected disk fault, then recovered by itself with no data lost. The cause isn't verified yet ([#2128](https://github.com/reliaburger/reliaburger/issues/2128)).

## [0.2.8] - 2026-11-12

"Agents you can trust, built faster": an agent proposes a change, and a person or a policy approves it and can undo it. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.8), [release log](docs/release-log.md#028-agents-you-can-trust-built-faster).

### Upgrading

- A 0.2.7 cluster can't roll onto 0.2.8: start a fresh cluster. The protocol moved from 57 to 58 and the state format from 73 to 74 ([upgrading from 0.2.7](docs/releasing.md#upgrading-from-027)).
- `relish status -o json` is now the cluster summary, not a list of instances. A script that read the list should use `relish apps --instances -o json` ([#1788](https://github.com/reliaburger/reliaburger/issues/1788)).
- `relish agent context` has a `data.status` section instead of `data.faults`, `data.alerts` and `data.apps`.
- `relish agent guide`'s default budget is 80 KiB and `relish agent schema`'s is 40 KiB; every other agent command keeps 24 KiB.

### Added

- Proposals: `relish agent propose` asks for an `apply`, `scale`, `rollback`, `stop` or `delete`, the cluster works out the diff, the blast radius and the undo command, and `relish proposal approve` applies it. `relish undo` puts an applied proposal back for 24 hours ([#1682](https://github.com/reliaburger/reliaburger/issues/1682)).
- Agent tokens: `relish token create --agent` makes a token that can propose changes but can't make any directly.
- Policies with `applies_to = "proposals"` can refuse a proposal or approve one without a person, and `relish policy test --proposal` tries them offline.
- Leases: an agent takes a short lease on an app or a namespace, other changes are refused as `lease_held`, and `--break-lease` takes one over. `relish lease` lists, takes, renews, releases and breaks them ([#1686](https://github.com/reliaburger/reliaburger/issues/1686)).
- `relish mcp` makes and renews a read-only token of its own from an admin context, and `relish mcp --propose` adds the proposing and lease tools ([#1730](https://github.com/reliaburger/reliaburger/issues/1730)).
- `relish verify` checks every node's `bun` and your `relish` against the published release, byte for byte, and works on an air-gapped cluster with `--metadata` and `--artefacts` ([#1689](https://github.com/reliaburger/reliaburger/issues/1689)).
- `relish timeline` merges events, the audit log and deploys over a window, and `relish agent explain --placement`, `--restart` and `--refusal` say which rule decided ([#1685](https://github.com/reliaburger/reliaburger/issues/1685)).
- `relish apps` lists apps, problems first, and `relish nodes` gains version, usage and allocation ([#1777](https://github.com/reliaburger/reliaburger/issues/1777)).
- `relish status --check` sets the exit code from the verdict ([#1777](https://github.com/reliaburger/reliaburger/issues/1777)).
- `relish gym run` tests your own agent against known faults in a staging namespace, scores it and cleans up ([#1683](https://github.com/reliaburger/reliaburger/issues/1683)).
- `relish agent patch apply` applies a unified diff to a patch workspace, all or nothing ([#1691](https://github.com/reliaburger/reliaburger/issues/1691)).
- Every agent envelope and `candidate.json` carry the source digest of the build ([#1694](https://github.com/reliaburger/reliaburger/issues/1694)).
- Every release carries a signed `.mcpb` bundle of `relish mcp` per platform ([#1695](https://github.com/reliaburger/reliaburger/issues/1695)).

### Changed

- `relish status` fits the whole cluster on one screen: a verdict (`HEALTHY`, `DEGRADED` or `DOWN`), then one line per part of the cluster. The instance list moved to `relish apps --instances` ([#1777](https://github.com/reliaburger/reliaburger/issues/1777), [#1788](https://github.com/reliaburger/reliaburger/issues/1788)).

### Fixed

- After a SIGKILL during a rollout and then a power cut, a node could exit at every start and never rejoin ([#1849](https://github.com/reliaburger/reliaburger/issues/1849)).
- An agent-loop turn could wait on an fsync of an instance record, or on a blocking file seek in the log reader ([#1853](https://github.com/reliaburger/reliaburger/issues/1853), [#1857](https://github.com/reliaburger/reliaburger/issues/1857)).
- One slow inventory read on a busy node could drop its backends from discovery for a few seconds, so ingress answered 502 ([#1855](https://github.com/reliaburger/reliaburger/issues/1855)).
- A `council_partition` fault cuts Raft in both directions, and healing removes exactly the addresses it blocked ([#1810](https://github.com/reliaburger/reliaburger/issues/1810), [#1820](https://github.com/reliaburger/reliaburger/issues/1820)).
- A new or revoked API token takes effect on every node at once, not after up to 5 s on followers ([#1809](https://github.com/reliaburger/reliaburger/issues/1809)).
- A decrypted secret whose plaintext starts with `PROVIDER[` is no longer sent to a secret provider ([#1819](https://github.com/reliaburger/reliaburger/issues/1819)).
- An app that sets only a short health `interval` gets a matching default timeout instead of a refusal.
- A Smoker `pause` of a process-runtime instance on macOS no longer leaves it `runtime_unknown` for good ([#1772](https://github.com/reliaburger/reliaburger/issues/1772)).
- `brew install reliaburger/tap/relish` works on older Command Line Tools: the formula has bottles ([#1712](https://github.com/reliaburger/reliaburger/issues/1712)).
- Redacting a report twice can no longer expose URL credentials the first pass had hidden ([#1717](https://github.com/reliaburger/reliaburger/issues/1717)).
- `rustix` 1.1.6, for RUSTSEC-2026-0486 ([#1862](https://github.com/reliaburger/reliaburger/issues/1862)).

### Known issues

- Bun's memory grows for the whole of a 24-hour run at 20,000 jobs a second ([#1417](https://github.com/reliaburger/reliaburger/issues/1417)). A later run on 0.2.8 found it's glibc keeping freed memory after log queries, and it levels off.
- The slow agent-loop turn from 0.2.7's final isn't proven fixed ([#1707](https://github.com/reliaburger/reliaburger/issues/1707)).
- `relish mcp` isn't in the MCP Registry yet, and MCP clients show the bundle as unsigned ([#1695](https://github.com/reliaburger/reliaburger/issues/1695), [#1838](https://github.com/reliaburger/reliaburger/issues/1838)).
- The macOS `relish` isn't notarised, so macOS may ask before running it the first time.
- It ships with the `zstd` 0.13 advisories under a reviewed exception ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)).

## [0.2.7] - 2026-11-07

"Built for humans and their agents": a read-only, JSON-only way for an AI agent to read your cluster, with no LLM inside `bun`. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.7), [release log](docs/release-log.md#027-built-for-humans-and-their-agents).

### Upgrading

- A 0.2.6 cluster can roll onto 0.2.7 in place with `relish upgrade start v0.2.7`: it keeps protocol 57 and state format 73 ([upgrading from 0.2.6](docs/releasing.md#upgrading-from-026)).
- Nobody had walked a cluster from the published 0.2.6 to the published 0.2.7 when it shipped. If the walk fails, a fresh cluster still works.

### Added

- `relish agent`, a command family that answers an agent in one JSON envelope within a byte budget ([#1565](https://github.com/reliaburger/reliaburger/issues/1565)).
- `relish agent context` and `diagnose` read the cluster; `manual` and `source` read the manual and the exact source the binary was built from ([#1570](https://github.com/reliaburger/reliaburger/issues/1570), [#1571](https://github.com/reliaburger/reliaburger/issues/1571)).
- `relish agent patch` builds and tries a fix on a throwaway cluster ([#1574](https://github.com/reliaburger/reliaburger/issues/1574)).
- `relish agent report` drafts a redacted bug report for a person to post ([#1575](https://github.com/reliaburger/reliaburger/issues/1575)).
- `relish mcp` serves the same commands as read-only MCP tools ([#1094](https://github.com/reliaburger/reliaburger/issues/1094)), and `relish agent setup` wires them into the agents on a machine ([#1581](https://github.com/reliaburger/reliaburger/issues/1581)).
- Every command takes `-o json` ([#1566](https://github.com/reliaburger/reliaburger/issues/1566)).
- Every release file carries a build provenance attestation ([#1583](https://github.com/reliaburger/reliaburger/issues/1583)).

### Known issues

- One journal turn in the 8-hour final took 1,215 ms against the 1 s budget ([#1707](https://github.com/reliaburger/reliaburger/issues/1707)).
- It ships with the `zstd` 0.13 advisories under a reviewed exception ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)).

## [0.2.6] - 2026-11-06

The rest of the evaluation's bugs, and setup over SSH. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.6), [release log](docs/release-log.md#026-the-rest-of-the-evaluations-bugs-and-setup-over-ssh).

### Upgrading

- A 0.2.5 cluster can't roll onto 0.2.6: start a fresh cluster. The protocol moved from 56 to 57; the state format stays at 73 ([upgrading from 0.2.5](docs/releasing.md#upgrading-from-025)).

### Added

- `relish setup --ssh` builds a cluster on Linux machines you already have, past the seven-seat council cap too ([#1529](https://github.com/reliaburger/reliaburger/issues/1529)).
- Node certificates name the node's address as an IP SAN, so a strict client can connect by address ([#1508](https://github.com/reliaburger/reliaburger/issues/1508)).

### Fixed

- A secure cluster's eighth node no longer restarts for ever: a node with no Raft seat reads the leader's view of the security state ([#1477](https://github.com/reliaburger/reliaburger/issues/1477)).
- Bun with eBPF starts on Linux 7.0 ([#1557](https://github.com/reliaburger/reliaburger/issues/1557)).
- `relish logs --since` stays inside its window for a quiet app ([#1515](https://github.com/reliaburger/reliaburger/issues/1515)).

### Known issues

- A network partition fault can be refused when its source's cgroup lookup is slow ([#1601](https://github.com/reliaburger/reliaburger/issues/1601)).
- One compaction turn in the 8-hour final took 1,232 ms against the 1 s budget ([#1606](https://github.com/reliaburger/reliaburger/issues/1606)).
- It ships with the `zstd` 0.13 advisories under a reviewed exception ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)).

## [0.2.5] - 2026-11-03

Bugs an outside evaluation found: a patch release for product bugs an external evaluation of 0.2.0 ([#1080](https://github.com/reliaburger/reliaburger/issues/1080)) found. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.5), [release log](docs/release-log.md#025-bugs-an-outside-evaluation-found).

### Upgrading

- A 0.2.4 cluster can't roll onto 0.2.5: start a fresh cluster. The protocol moved from 55 to 56 and the state format from 72 to 73 ([upgrading from 0.2.4](docs/releasing.md#upgrading-from-024)).
- `relish logs-export --dest DIR` now writes where `relish` runs, not on the node ([#1499](https://github.com/reliaburger/reliaburger/issues/1499)).

### Changed

- Spare nodes join as Raft learners up to the council cap ([#1494](https://github.com/reliaburger/reliaburger/issues/1494)).

### Fixed

- `relish token create` and the other token commands work on any node, and a new token works at once ([#1496](https://github.com/reliaburger/reliaburger/issues/1496)).
- Issued certificates name their issuer's key, so strict verifiers accept the API ([#1497](https://github.com/reliaburger/reliaburger/issues/1497)).
- The Kubernetes importer keeps an init container's `env` ([#1498](https://github.com/reliaburger/reliaburger/issues/1498)).
- An app can be deleted and applied straight back ([#1500](https://github.com/reliaburger/reliaburger/issues/1500), fixed in part).
- The `relish audit` table names every app an apply touched ([#1501](https://github.com/reliaburger/reliaburger/issues/1501)).
- `relish logs --tail` stays current once an app has logged for a while ([#1493](https://github.com/reliaburger/reliaburger/issues/1493)).

### Known issues

- Delete then re-apply wasn't reproduced on real multi-node runc, so [#1500](https://github.com/reliaburger/reliaburger/issues/1500) stayed open into 0.2.6.
- Secure clusters with more nodes than the council cap still restart the extra nodes ([#1477](https://github.com/reliaburger/reliaburger/issues/1477), fixed in 0.2.6).
- It ships with the `zstd` 0.13 advisories under a reviewed exception ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)), and with RUSTSEC-2026-0433 in `pulldown-cmark`, which it doesn't expose.

## [0.2.4] - 2026-10-30

Extension points: ways to bend Reliaburger without forking it. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.4), [release log](docs/release-log.md#024-extension-points).

### Upgrading

- A 0.2.3 cluster can't roll onto 0.2.4: start a fresh cluster. The protocol moved from 53 to 55 and the state format from 70 to 72 ([upgrading from 0.2.3](docs/releasing.md#upgrading-from-023)).

### Added

- `[policy.*]` rules in CEL that deny, warn or audit, with fill-only defaults and `relish policy audit`, on the one apply path that `relish apply` and GitOps share ([#1302](https://github.com/reliaburger/reliaburger/issues/1302)).
- `[template.*]` and `[use.*]`: templates that expand to ordinary apps ([#1302](https://github.com/reliaburger/reliaburger/issues/1302)).
- Sidecars, stop hooks and gated runtime knobs ([#1302](https://github.com/reliaburger/reliaburger/issues/1302)).
- An exec secret provider ([#1302](https://github.com/reliaburger/reliaburger/issues/1302)).
- A contract for running your own controller ([#1302](https://github.com/reliaburger/reliaburger/issues/1302)).

### Fixed

- A restarting node keeps its replicas instead of the leader moving them ([#1449](https://github.com/reliaburger/reliaburger/issues/1449)).
- The slow agent-loop turn 0.2.3's day run found ([#1419](https://github.com/reliaburger/reliaburger/issues/1419)).
- Capture files the log store has already saved are reclaimed, so they no longer fill a node's disk ([#1418](https://github.com/reliaburger/reliaburger/issues/1418), [#1479](https://github.com/reliaburger/reliaburger/issues/1479)).

### Known issues

- It ships with the `zstd` 0.13 advisories under a reviewed exception ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)).
- `relish logs --tail` can keep returning the same old lines once an app has logged for a while ([#1493](https://github.com/reliaburger/reliaburger/issues/1493), fixed in 0.2.5).

## [0.2.3] - 2026-10-28

Two billion a day: one node runs 14,917 host-job tasks a second and three run 29,350, and a real 24-hour day on three nodes counted 1.81 billion. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.3), [release log](docs/release-log.md#023-two-billion-a-day).

### Upgrading

- A 0.2.2 cluster can roll onto 0.2.3 in place with `relish upgrade start v0.2.3`: it keeps protocol 53 and state format 70, the first release to keep its predecessor's formats ([upgrading from 0.2.2](docs/releasing.md#upgrading-from-022)).
- Expect your apps to restart, and sometimes move, once per node during the walk ([#1449](https://github.com/reliaburger/reliaburger/issues/1449), fixed in 0.2.4).

### Changed

- Host jobs run faster: 14,917 tasks a second on one node and 29,350 on three ([#1030](https://github.com/reliaburger/reliaburger/issues/1030), [#1031](https://github.com/reliaburger/reliaburger/issues/1031)).
- `relish bench` reports per-node successes and fails a node more than 20% over its fair share ([#1362](https://github.com/reliaburger/reliaburger/issues/1362)).

### Fixed

- The two disk writes that could hold a node's agent loop for seconds in 0.2.2 moved off the loop ([#1263](https://github.com/reliaburger/reliaburger/issues/1263), [#1340](https://github.com/reliaburger/reliaburger/issues/1340)).
- `age` 0.11.5 drops the dependency behind RUSTSEC-2026-0387 ([#1333](https://github.com/reliaburger/reliaburger/issues/1333)).

### Known issues

- A restarting node's replicas are replaced, and sometimes moved ([#1449](https://github.com/reliaburger/reliaburger/issues/1449)).
- An upgrade's commit can hold the agent loop while a disk stalls ([#1381](https://github.com/reliaburger/reliaburger/issues/1381)).
- Over a 24-hour run at full rate, Bun's memory grew all day ([#1417](https://github.com/reliaburger/reliaburger/issues/1417)), a node's disk filled ([#1418](https://github.com/reliaburger/reliaburger/issues/1418)) and one turn ran 1 to 2.5 s ([#1419](https://github.com/reliaburger/reliaburger/issues/1419)).
- It ships with the `zstd` 0.13 advisories ([#1367](https://github.com/reliaburger/reliaburger/issues/1367)) and RUSTSEC-2026-0414 in `pulldown-cmark`, which needs an option Reliaburger never sets.

## [0.2.2] - 2026-10-25

UX polish: the CLI review, Kubernetes import and export fidelity, and chaos for jobs. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.2), [release log](docs/release-log.md#022-ux-polish).

### Upgrading

- A 0.2.1 cluster can't roll onto 0.2.2: start a fresh cluster. The protocol moved from 52 to 53 and the state format from 69 to 70 ([upgrading from 0.2.1](docs/releasing.md#upgrading-from-021)).
- There's no Intel macOS build any more, and the installer refuses Intel Macs. 0.2.1 is the last release with `relish-macos-x86_64` ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)).
- The installer asks for a mode; pass `--laptop` for the laptop cluster ([#1051](https://github.com/reliaburger/reliaburger/issues/1051)).
- A one-shot `relish exec` exits with the command's exit code ([#522](https://github.com/reliaburger/reliaburger/issues/522)).

### Added

- `relish events` ([#522](https://github.com/reliaburger/reliaburger/issues/522)).
- Smoker can fault jobs and task arrays ([#704](https://github.com/reliaburger/reliaburger/issues/704)).
- A configurable per-command process limit for jobs ([#741](https://github.com/reliaburger/reliaburger/issues/741)).
- Runnable demos and examples for rollouts, GitOps, secrets, shared runc, egress and TLS, showing CPU and memory as they run ([#705](https://github.com/reliaburger/reliaburger/issues/705), [#671](https://github.com/reliaburger/reliaburger/issues/671)).

### Changed

- The CLI review: `relish fmt` keeps comments, with fixes to `-o`, exit codes and `resolve --namespace` ([#522](https://github.com/reliaburger/reliaburger/issues/522)).
- Kubernetes import and export no longer lose data silently, and correlate Services by label selector ([#703](https://github.com/reliaburger/reliaburger/issues/703)).
- `relish lint` and `relish apply` warn when a host app's init container uses a bare command name ([#1047](https://github.com/reliaburger/reliaburger/issues/1047)).

### Fixed

- Host apps' init containers run as host specs and are checked against the allowlist ([#935](https://github.com/reliaburger/reliaburger/issues/935)).
- A namespaced build whose destination is outside its namespace is refused ([#1076](https://github.com/reliaburger/reliaburger/issues/1076)).
- A process job that exits non-zero on macOS is retried ([#934](https://github.com/reliaburger/reliaburger/issues/934)).
- The slow health-probe and discovery journal writes 0.2.1 shipped with ([#1255](https://github.com/reliaburger/reliaburger/issues/1255), [#1266](https://github.com/reliaburger/reliaburger/issues/1266)).
- Outbound HTTPS no longer trusts the distrusted emSign intermediates, RUSTSEC-2026-0381 to -0383 ([#1269](https://github.com/reliaburger/reliaburger/issues/1269)).

### Removed

- The Intel macOS build ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)).

### Known issues

- Two writes still wait on the agent loop, so a slow disk can hold a node's loop for seconds ([#1263](https://github.com/reliaburger/reliaburger/issues/1263), [#1340](https://github.com/reliaburger/reliaburger/issues/1340), fixed in 0.2.3).
- It ships with RUSTSEC-2026-0387 under a reviewed exception ([#1318](https://github.com/reliaburger/reliaburger/issues/1318)), which 0.2.3 removes.

## [0.2.1] - 2026-10-21

Cluster safety: the data-loss and availability bugs the 10 October audit ([#674](https://github.com/reliaburger/reliaburger/issues/674)) found that predate jobs. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.1), [release log](docs/release-log.md#021-cluster-safety).

### Upgrading

- A 0.2.0 cluster can't roll onto 0.2.1: start a fresh cluster. The protocol moved from 51 to 52 and the state format from 68 to 69 ([upgrading from 0.2.0](docs/releasing.md#upgrading-from-020)).
- Tokens have to be reissued anyway: 0.2.1 stores their hashes differently ([#918](https://github.com/reliaburger/reliaburger/issues/918)).
- Clusters are mTLS by default ([#915](https://github.com/reliaburger/reliaburger/issues/915)).
- An app whose health timeout is longer than its interval is refused ([#1019](https://github.com/reliaburger/reliaburger/issues/1019)).
- An image app is refused when the node has no container runtime ([#926](https://github.com/reliaburger/reliaburger/issues/926)).

### Changed

- Rollouts go node by node, keep capacity on an auto-rollback, and mark a failed rollout `RolloutFailed` ([#830](https://github.com/reliaburger/reliaburger/issues/830)).
- The scheduler holds a stale node's placements for a grace period and places what fits, with a reason for the rest ([#869](https://github.com/reliaburger/reliaburger/issues/869)).
- GitOps prunes only what it wrote, and its configuration lives in Raft ([#824](https://github.com/reliaburger/reliaburger/issues/824)).
- The quickstart bundles Lima 2.2.1 ([#983](https://github.com/reliaburger/reliaburger/issues/983)).
- `relish local stop` powers VMs off from inside instead of power-cutting them ([#1023](https://github.com/reliaburger/reliaburger/issues/1023)).

### Fixed

- Registry images stay durable after a node is lost, and untagged images expire ([#826](https://github.com/reliaburger/reliaburger/issues/826)).
- Council recoveries are fenced by epoch and recovery id, and councils stay odd ([#825](https://github.com/reliaburger/reliaburger/issues/825)).
- Gossip is hardened against oversized datagrams and replays ([#854](https://github.com/reliaburger/reliaburger/issues/854)).
- Every chaos fault is reverted when Bun restarts ([#828](https://github.com/reliaburger/reliaburger/issues/828)).
- A power cut while the Raft store grows can't leave a store that won't open ([#1024](https://github.com/reliaburger/reliaburger/issues/1024)).
- A leader that couldn't prove its leadership no longer forwards API calls to itself until it runs out of memory ([#1069](https://github.com/reliaburger/reliaburger/issues/1069)).
- Batch cancel, results and logs are forwarded before a follower answers not found ([#1192](https://github.com/reliaburger/reliaburger/issues/1192)).

### Known issues

- A slow disk can hold a node's agent loop for seconds ([#1255](https://github.com/reliaburger/reliaburger/issues/1255), [#1266](https://github.com/reliaburger/reliaburger/issues/1266), fixed in 0.2.2).
- Outbound HTTPS trusts the distrusted emSign intermediates, RUSTSEC-2026-0381 to -0383, as 0.2.0's does; cluster mTLS isn't affected ([#1269](https://github.com/reliaburger/reliaburger/issues/1269), fixed in 0.2.2).

## [0.2.0] - 2026-10-16

"A million jobs": one-off jobs, cron, deployment hooks and task arrays share one durable lifecycle, and accepted outcomes survive a leader change. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.0), [release log](docs/release-log.md#020-a-million-jobs).

### Upgrading

- A 0.1.6 cluster can't roll onto 0.2.0: start a fresh cluster. The protocol moved from 46 to 51 and the state format from 63 to 68, and a council backup from 0.1.6 can't seed a 0.2.0 cluster ([upgrading from 0.1.6](docs/releasing.md#upgrading-from-016)).
- Nothing the old council held comes across: re-encrypt secrets, create tokens again, trust the new CA, and export job history and snapshot volumes first.
- Every job names its runtime explicitly instead of having it inferred.
- Namespaces are isolated by default, with egress allowlists ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).

### Added

- Compact task arrays: a template and a count, not a record per task ([#266](https://github.com/reliaburger/reliaburger/issues/266), [#588](https://github.com/reliaburger/reliaburger/issues/588)).
- One job lifecycle for one-off jobs, cron, deployment hooks and task arrays ([#638](https://github.com/reliaburger/reliaburger/issues/638), [#642](https://github.com/reliaburger/reliaburger/issues/642)).
- Fresh, shared and host executors, and timed throughput scenarios in `relish bench` ([#654](https://github.com/reliaburger/reliaburger/issues/654), [#639](https://github.com/reliaburger/reliaburger/issues/639), [#640](https://github.com/reliaburger/reliaburger/issues/640)).
- Fair shares across namespaces, bounded job storage, per-definition job history, job metrics and failure alerts ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).
- A durable audit log, read with `relish audit` ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).
- A signed upgrade path ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).
- `relish upgrade check` says when a release needs a fresh cluster instead of a rolling upgrade.

### Fixed

- API authorisation holes closed and host-path sources gated ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).
- Job leases count in app placement ([#675](https://github.com/reliaburger/reliaburger/issues/675)–[#691](https://github.com/reliaburger/reliaburger/issues/691)).

### Known issues

- The quickstart still pins Lima 2.1.0, with its port-forwarder leak ([#982](https://github.com/reliaburger/reliaburger/issues/982)) and CVE-2026-53657; 0.2.1 bundles Lima 2.2.1 ([#983](https://github.com/reliaburger/reliaburger/issues/983)).

## [0.1.6] - 2026-10-07

Operations security: image trust, CA rotation and token lifecycle. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.6), [release log](docs/release-log.md#016-operations-security).

### Upgrading

- A 0.1.5 cluster can't roll onto 0.1.6: start a fresh cluster. The protocol moved from 40 to 46 and the state format from 58 to 63 ([upgrading from 0.1.5](docs/releasing.md#upgrading-from-015)).
- Images bind to a digest at apply. Apply again to pick up a tag that has moved; an apply fails if the registry doesn't answer and the pull-through cache doesn't hold the tag ([#361](https://github.com/reliaburger/reliaburger/issues/361)).
- `deployer` and `read-only` tokens expire after 90 days unless you pass `--ttl-days` or `--no-expiry`, so check what your CI holds ([#363](https://github.com/reliaburger/reliaburger/issues/363)).
- Back up the root CA yourself with `relish ca backup`: `relish ca rotate` asks for the backup ([#362](https://github.com/reliaburger/reliaburger/issues/362)).

### Added

- Upstream trust rules, and cosign signatures checked on upstream images before deploy ([#361](https://github.com/reliaburger/reliaburger/issues/361)).
- Several CAs per role rotated through Raft, `relish ca backup` and `relish ca verify`, and intermediate rotation signed with the root backup ([#362](https://github.com/reliaburger/reliaburger/issues/362)).
- Token rotation with a grace period ([#363](https://github.com/reliaburger/reliaburger/issues/363)).
- A secret key per namespace, opt-in with `secret_key = true` ([#363](https://github.com/reliaburger/reliaburger/issues/363)).

### Fixed

- A consumer sync's inventory read gets an agent-loop turn of its own ([#603](https://github.com/reliaburger/reliaburger/issues/603)).
- Every file lock, the Raft recovery lock included, unlocks before it closes ([#606](https://github.com/reliaburger/reliaburger/issues/606), [#613](https://github.com/reliaburger/reliaburger/issues/613)).
- The quickstart guest leaves its clock to Lima's guest agent ([#608](https://github.com/reliaburger/reliaburger/issues/608)).
- A network partition fault waits until every caller is cut ([#625](https://github.com/reliaburger/reliaburger/issues/625)).

## [0.1.5] - 2026-10-06

Bug fixes: the 0.1.4 soak findings and a codebase audit. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.5), [release log](docs/release-log.md#015-bug-fixes).

### Upgrading

- A 0.1.4 cluster can't roll onto 0.1.5: start a fresh cluster. The protocol moved from 34 to 40 and the state format from 49 to 58 ([upgrading from 0.1.4](docs/releasing.md#upgrading-from-014)).

### Added

- The token list shows scope, expiry and last use, and an hourly sweep removes expired tokens but never the last Admin ([#483](https://github.com/reliaburger/reliaburger/issues/483)).

### Fixed

- Council recovery keeps its restored tokens and recovers from a log that was never snapshotted ([#477](https://github.com/reliaburger/reliaburger/issues/477)–[#479](https://github.com/reliaburger/reliaburger/issues/479)).
- Disk pressure is measured on the real disk, and a voter whose Raft core stopped on a full disk restarts ([#480](https://github.com/reliaburger/reliaburger/issues/480), [#510](https://github.com/reliaburger/reliaburger/issues/510)).
- Remote backends stay routed when a node stops or rolls its last local replica ([#481](https://github.com/reliaburger/reliaburger/issues/481)).
- Snapshot commands go to the node holding the app's volume ([#482](https://github.com/reliaburger/reliaburger/issues/482)).
- A retired runc intent is scrubbed of decrypted environment values ([#476](https://github.com/reliaburger/reliaburger/issues/476)).
- A consumer sync no longer runs over the agent loop's turn budget ([#505](https://github.com/reliaburger/reliaburger/issues/505)).
- A peer TLS connection retires when its client leaf expires ([#509](https://github.com/reliaburger/reliaburger/issues/509)).
- A guest clock step can't crash-loop a node ([#607](https://github.com/reliaburger/reliaburger/issues/607)).
- A codebase audit's 28 fixes, across volumes, logs, metrics, the registry, token scope, ingress, DNS, batch, cron, GitOps and `apply --dry-run` ([#528](https://github.com/reliaburger/reliaburger/issues/528)–[#555](https://github.com/reliaburger/reliaburger/issues/555)).

## [0.1.4] - 2026-10-03

Cross-node logs and events, and security fixes. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.4), [release log](docs/release-log.md#014-cross-node-logs-and-events-security-fixes).

### Upgrading

- A 0.1.3 cluster can't roll onto 0.1.4: start a fresh cluster. The protocol moved from 33 to 34; the state format stays at 49 ([upgrading from 0.1.3](docs/releasing.md#upgrading-from-013)).
- A namespace-scoped token can no longer read the cluster-wide event stream ([#468](https://github.com/reliaburger/reliaburger/issues/468)).

### Added

- `relish logs --until`, `--instance` and a regular-expression `--grep` ([#458](https://github.com/reliaburger/reliaburger/issues/458)).
- Separate stderr capture for process workloads ([#466](https://github.com/reliaburger/reliaburger/issues/466)) and a `--stream` filter ([#467](https://github.com/reliaburger/reliaburger/issues/467)).
- A cluster-wide live event stream ([#469](https://github.com/reliaburger/reliaburger/issues/469)).
- Audit events name who minted or revoked a token or rotated the secret key ([#473](https://github.com/reliaburger/reliaburger/issues/473)).
- Image references with both a tag and a digest ([#455](https://github.com/reliaburger/reliaburger/issues/455)).

### Fixed

- Rollback works over the merged history, at the app's scale ([#459](https://github.com/reliaburger/reliaburger/issues/459), [#489](https://github.com/reliaburger/reliaburger/issues/489)).
- The TUI's job detail shows the selected node's run ([#460](https://github.com/reliaburger/reliaburger/issues/460)).
- Decrypted secrets stay out of world-readable runc bundles and are deleted with the instance ([#475](https://github.com/reliaburger/reliaburger/issues/475)).
- Finalising a secret rotation no longer strands the root CA backup ([#472](https://github.com/reliaburger/reliaburger/issues/472)).

### Known issues

- Consumer syncs can run over the agent loop's turn budget ([#505](https://github.com/reliaburger/reliaburger/issues/505)).
- A pooled peer connection can present an expired leaf ([#509](https://github.com/reliaburger/reliaburger/issues/509)).
- The leader can resign for disk pressure over unexported logs ([#510](https://github.com/reliaburger/reliaburger/issues/510)).

## [0.1.3] - 2026-10-03

Agent loop, observability and test quality: a node agent that never waits inline on slow work, plus cluster-wide views. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.3), [release log](docs/release-log.md#013-agent-loop-observability-and-test-quality).

### Upgrading

- A 0.1.2 cluster can't roll onto 0.1.3: start a fresh cluster. The protocol moved from 28 to 33 and the state format from 47 to 49 ([upgrading from 0.1.2](docs/releasing.md#upgrading-from-012)).
- Instance names are numbered across the cluster: three `frontend` replicas on three nodes are `frontend-0`, `-1` and `-2`, not three `frontend-0`s ([#398](https://github.com/reliaburger/reliaburger/issues/398)).
- `/v1/jobs` respects a token's namespace scope ([#385](https://github.com/reliaburger/reliaburger/issues/385)).
- A rolling upgrade or rollback on a council of exactly two voters is refused before it starts ([#371](https://github.com/reliaburger/reliaburger/issues/371)).

### Added

- Live logs, deploy history, events and jobs answer for the whole cluster, whichever node serves them ([#365](https://github.com/reliaburger/reliaburger/issues/365)).
- A "blocked by quota" status for apps the scheduler won't place ([#326](https://github.com/reliaburger/reliaburger/issues/326)).
- `relish council status`, a council line in `relish status`, and `relish wtf` findings for a fenced node, an epoch split or two leaders ([#424](https://github.com/reliaburger/reliaburger/issues/424)).
- A turn meter, `bun_agent_loop_turn_seconds`, for every agent-loop turn ([#351](https://github.com/reliaburger/reliaburger/issues/351)).
- The installers show what they're downloading ([#395](https://github.com/reliaburger/reliaburger/issues/395)).

### Changed

- Status reads a published snapshot, so `relish status`, the dashboard and the API never queue behind the agent loop ([#351](https://github.com/reliaburger/reliaburger/issues/351)).
- Metrics queries are streamed, so memory no longer grows with history ([#377](https://github.com/reliaburger/reliaburger/issues/377)).

### Fixed

- Restarting Bun no longer moves a managed-volume app onto an empty volume; `relish wtf` reports an app waiting for its volume's node ([#423](https://github.com/reliaburger/reliaburger/issues/423)).
- No split brain after `relish council recover --force`: old voters are fenced on the old epoch ([#424](https://github.com/reliaburger/reliaburger/issues/424)).
- Council snapshots install every entry ([#426](https://github.com/reliaburger/reliaburger/issues/426), [#427](https://github.com/reliaburger/reliaburger/issues/427)).
- The scheduler holds capacity reservations between ticks, and a daemon's own copy no longer counts against it ([#432](https://github.com/reliaburger/reliaburger/issues/432)–[#434](https://github.com/reliaburger/reliaburger/issues/434)).
- Stale healthy endpoints expire, and `cluster stop` waits for workers to confirm ([#431](https://github.com/reliaburger/reliaburger/issues/431), [#435](https://github.com/reliaburger/reliaburger/issues/435), [#436](https://github.com/reliaburger/reliaburger/issues/436)).
- Status never reports a live instance's pid or exit code as missing ([#358](https://github.com/reliaburger/reliaburger/issues/358), [#389](https://github.com/reliaburger/reliaburger/issues/389)).
- A stop no longer fails when the runtime is slow ([#387](https://github.com/reliaburger/reliaburger/issues/387), [#393](https://github.com/reliaburger/reliaburger/issues/393)).

## [0.1.2] - 2026-10-01

Images: multi-platform builds and pulls. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.2), [release log](docs/release-log.md#012-images).

### Upgrading

- A 0.1.1 cluster can't roll onto 0.1.2: start a fresh cluster. The protocol moved from 27 to 28 and the state format from 46 to 47 ([upgrading from 0.1.1](docs/releasing.md#upgrading-from-011)).

### Added

- Multi-platform images: `relish build` builds `linux/amd64` and `linux/arm64` by default, and every node runs the platform that matches it ([#248](https://github.com/reliaburger/reliaburger/issues/248)).
- `relish images` shows each image's platforms ([#248](https://github.com/reliaburger/reliaburger/issues/248)).
- A build cache cap and Buildah storage pruning ([#248](https://github.com/reliaburger/reliaburger/issues/248)).

### Changed

- An upgrade to a release with other formats, or a rollback to a version some node lacks, is refused before a run is recorded ([#339](https://github.com/reliaburger/reliaburger/issues/339), [#350](https://github.com/reliaburger/reliaburger/issues/350)).
- When a node dies its replicas spread over the survivors, and healthy ones stay in place ([#346](https://github.com/reliaburger/reliaburger/issues/346), [#349](https://github.com/reliaburger/reliaburger/issues/349)).

### Fixed

- The pull-through cache holds every platform of a multi-platform upstream image, not just the first puller's ([#353](https://github.com/reliaburger/reliaburger/issues/353), [#354](https://github.com/reliaburger/reliaburger/issues/354)).

## [0.1.1] - 2026-09-30

Bug fixes: every bug known from 0.1.0's soak, early users and a static review. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.1), [release log](docs/release-log.md#011-bug-fixes).

### Upgrading

- A 0.1.0 cluster can't roll onto 0.1.1: start a fresh cluster. The protocol is still 27, but the state format moved from 44 to 46 ([upgrading from 0.1.0](docs/releasing.md#upgrading-from-010)).
- The `logs`, `metrics`, `admin` and `secret-write` permissions now gate every route that needs them, and rollback needs `deploy` ([#298](https://github.com/reliaburger/reliaburger/issues/298), [#325](https://github.com/reliaburger/reliaburger/issues/325)).
- The autoscaler refuses `min = 0` ([#299](https://github.com/reliaburger/reliaburger/issues/299)).

### Added

- `relish inspect` lists every instance across the cluster, with its node ([#306](https://github.com/reliaburger/reliaburger/issues/306)).
- `relish wtf` reports each node's build and warns when nodes run different ones ([#306](https://github.com/reliaburger/reliaburger/issues/306)).

### Fixed

- A redeploy updates the app's ingress host ([#307](https://github.com/reliaburger/reliaburger/issues/307)).
- Log forwarders resume from their checkpoint after a restart ([#308](https://github.com/reliaburger/reliaburger/issues/308)).
- Departed nodes are forgotten, `relish nodes` shows dead nodes as dead, and `bun --version` includes the commit ([#276](https://github.com/reliaburger/reliaburger/issues/276)).
- Snapshot defects from the static review: restores, exports and uploads ([#291](https://github.com/reliaburger/reliaburger/issues/291)–[#294](https://github.com/reliaburger/reliaburger/issues/294)).
- GitOps defects from the static review, including signing that could be bypassed ([#295](https://github.com/reliaburger/reliaburger/issues/295)–[#297](https://github.com/reliaburger/reliaburger/issues/297), [#305](https://github.com/reliaburger/reliaburger/issues/305), [#328](https://github.com/reliaburger/reliaburger/issues/328)).
- The allocation error after a starved deploy ([#309](https://github.com/reliaburger/reliaburger/issues/309)).
- Mayo's memory growth over a long soak ([#310](https://github.com/reliaburger/reliaburger/issues/310)).
- `relish build` works on a laptop cluster ([#327](https://github.com/reliaburger/reliaburger/issues/327)).

### Known issues

- Multi-platform images don't run from Pickle; 0.1.2 fixes it.
- Rootless runc is standalone only.

## [0.1.0] - 2026-09-29

The first release: signed binaries, and a managed three-node laptop cluster from one `curl | sh`. [Release page](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.0), [release log](docs/release-log.md#010-the-first-release).

### Upgrading

- Nothing to upgrade from. 0.1.0 speaks protocol 27 and state format 44.

### Added

- Two binaries: `bun`, the node agent, and `relish`, the CLI.
- Clustering: gossip membership, a Raft council, a scheduler, automatic rescheduling and rolling self-upgrades.
- Networking: eBPF service discovery with cluster DNS, and an ingress proxy with TLS, streaming and connection draining.
- Security on by default: mTLS between nodes, single-use joins, workload identity, secrets encrypted at rest and signature-gated images.
- A built-in OCI registry (Pickle), metrics you can query with SQL, indexed logs, GitOps, a web dashboard, a terminal UI and a fault injector.
- `relish manual` for offline docs and `relish wtf` to diagnose a cluster.

### Known issues

- Multi-platform images don't run from Pickle.
- Rootless runc is standalone only.

[0.4.2]: https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2
[0.4.1]: https://github.com/reliaburger/reliaburger/releases/tag/v0.4.1
[0.4.0]: https://github.com/reliaburger/reliaburger/releases/tag/v0.4.0
[0.3.6]: https://github.com/reliaburger/reliaburger/releases/tag/v0.3.6
[0.2.8]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.8
[0.2.7]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.7
[0.2.6]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.6
[0.2.5]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.5
[0.2.4]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.4
[0.2.3]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.3
[0.2.2]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.2
[0.2.1]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.1
[0.2.0]: https://github.com/reliaburger/reliaburger/releases/tag/v0.2.0
[0.1.6]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.6
[0.1.5]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.5
[0.1.4]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.4
[0.1.3]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.3
[0.1.2]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.2
[0.1.1]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.1
[0.1.0]: https://github.com/reliaburger/reliaburger/releases/tag/v0.1.0
