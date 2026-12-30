# Clean-machine restore (PASS)

Started 2026-12-27T15:51:07Z, finished 2026-12-27T16:01:12Z. Verdict: **PASS** (0 failed).

- relish: a debug build of `f687fef55` for macOS (relish 0.4.2 (f687fef))
- Node binaries: `bun` and `relish` for Linux aarch64 from `f687fef55`, built with `--profile hollow` (optimised)
- Setup arguments: `none`
- Object store: SeaweedFS on 127.0.0.1:19816 (the guests' host.lima.internal), bucket `clean-restore`
- Evidence: this directory (the 1 s poll of `relish move status` is kept as its changes only, `move-status.changes.log`)

| Check | Result | Detail |
|---|---|---|
| object store | PASS | SeaweedFS on 127.0.0.1:19816, bucket clean-restore |
| first cluster | PASS | rb-2bab105530f4-1, rb-2bab105530f4-2, rb-2bab105530f4-3 at 192.168.104.1, 192.168.104.3, 192.168.104.4 |
| configure the first cluster | PASS | backups to s3://clean-restore/council and archives to s3://clean-restore/volumes every 300 s; volumes: rb-2bab105530f4-1 btrfs rb-2bab105530f4-2 btrfs rb-2bab105530f4-3 btrfs  |
| apps | PASS | cr-one on rb-2bab105530f4-1, cr-files and cr-redis on rb-2bab105530f4-2, cr-pg on rb-2bab105530f4-3 |
| write data | PASS | cr-one: marker 7aefeccb0398dd0c64bc6de809459af368c9f60159a84a5b1cf3cac8c7198556; cr-files: 210 entries; cr-pg: 20000 5fe1e74db1d372b977d29493b1f68863; cr-redis: 2000 71a55306145acef065c21bbdc6086d21 |
| archives and a backup after the writes | PASS | 1 council backups; newest archives listed in list-a-*.json |
| late writes | PASS | a table, a key, a file and an app, 267 s after the known data |
| destroy | PASS | three VMs powered off and deleted 3 s after the late writes |
| new machines | PASS | rb-crd2b90b-1 (node rb-2bab105530f4-1), rb-crd2b90b-2, rb-crd2b90b-3 at 192.168.104.5, 192.168.104.7, 192.168.104.6 |
| install | PASS | node 1 keeps rb-2bab105530f4-1's name and identity from the bootstrap directory; nodes 2 and 3 are new |
| council recover | PASS | rb-2bab105530f4-1 leads the recovered council: rb-2bab105530f4-1 1 0 - |
| enrol | PASS | rb-crd2b90b-2 and rb-crd2b90b-3 joined with single-use tokens |
| the late app is gone | PASS | cr-late, applied after the newest backup, isn't in the recovered council |
| cr-one: its home came back empty | INFO | the new rb-2bab105530f4-1 started cr-one on a new, empty volume (it wrote a new marker), as the manual warns |
| cr-one: download probe | INFO | 349 bytes in 0.001435 s by rb-2bab105530f4-1 (the manifest says 349) |
| cr-one: restore | PASS | requested +0.0 s, prepared +10.5 s, source-fenced +12.6 s, state-ready +16.7 s, activation-authorised +17.8 s, active +20.9 s, source-independent +22.0 s, completed +23.0 s |
| cr-one: marker | PASS | 7aefeccb0398dd0c64bc6de809459af368c9f60159a84a5b1cf3cac8c7198556, as written |
| cr-files: download probe | INFO | 16797148 bytes in 0.040523 s by rb-crd2b90b-2 (the manifest says 16797148) |
| cr-files: restore | PASS | requested +0.0 s, prepared +30.4 s, source-fenced +31.4 s, state-ready +34.6 s, activation-authorised +35.7 s, active +38.8 s, source-independent +39.9 s, completed +40.9 s |
| cr-redis: download probe | INFO | 24309 bytes in 0.001971 s by rb-crd2b90b-2 (the manifest says 24309) |
| cr-redis: restore | PASS | requested +0.0 s, prepared +2.1 s, source-fenced +3.2 s, state-ready +5.3 s, activation-authorised +6.3 s, active +11.6 s, source-independent +12.7 s, completed +13.7 s |
| cr-pg: download probe | INFO | 6441911 bytes in 0.021866 s by rb-crd2b90b-3 (the manifest says 6441911) |
| cr-pg: restore | PASS | requested +0.0 s, prepared +30.4 s, source-fenced +31.5 s, state-ready +35.7 s, activation-authorised +36.7 s, active +52.7 s, source-independent +53.8 s, completed +56.0 s |
| cr-files: byte for byte | PASS | identical: 210 entries, 204 files, 27268769 bytes; late.txt absent |
| cr-pg: rows | PASS | 20000 5fe1e74db1d372b977d29493b1f68863 (count and MD5 of every row, as written) |
| cr-pg: the late table is gone | PASS | written after the newest archive |
| cr-redis: keys | PASS | 2000 71a55306145acef065c21bbdc6086d21 (DBSIZE and MD5 of every value) |
| cr-redis: the late key is gone | PASS | written after the newest archive |
| after the restore | INFO | Summary: 0 critical, 4 warning, 0 unknown, 18 OK; council: rb-2bab105530f4-1 1 2 -  |

## Timings

| Step | Took |
|---|---|
| first cluster: relish setup --quickstart --nodes 3 | 71 s |
| configure backups, archives and labels (three Bun restarts) | 29 s |
| apps running (image pulls included) | 27 s |
| write the known data | 3 s |
| wait for archives and a council backup after the writes | 266 s |
| destroy: power off and delete three VMs | 1 s |
| new machines: create and boot three VMs | 25 s |
| install the release, the master key and the configuration | 12 s |
| list the council backups (on the new node 1) | 0 s |
| relish council recover --from (download, unseal, write) | 3 s |
| start the recovered node 1 until it leads | 2 s |
| enrol and start the two new nodes | 7 s |
| cr-one: relish snapshot list --from | 0 s |
| cr-one: restore, requested to completed (download, check, unpack, activate) | 23.8 s |
| cr-one: restore completed to running | 5 s |
| cr-files: relish snapshot list --from | 0 s |
| cr-files: restore, requested to completed (download, check, unpack, activate) | 42.0 s |
| cr-files: restore completed to running | 0 s |
| cr-redis: relish snapshot list --from | 0 s |
| cr-redis: restore, requested to completed (download, check, unpack, activate) | 14.5 s |
| cr-redis: restore completed to running | 0 s |
| cr-pg: relish snapshot list --from | 0 s |
| cr-pg: restore, requested to completed (download, check, unpack, activate) | 56.9 s |
| cr-pg: restore completed to running | 0 s |
| cr-files: running to first good read | 0 s |
| cr-pg: running to first good read | 0 s |
| cr-redis: running to first good read | 0 s |
| from the power cut to the last app's data checked | 203 s |
| decommission the two dead nodes | 0 s |

## Recovery point

| App | Newest archive taken | Lost at | Window |
|---|---|---|---|
| cr-one | 15:57:44Z | 15:57:49Z | 5 s |
| cr-files | 15:57:28Z | 15:57:49Z | 21 s |
| cr-redis | 15:57:28Z | 15:57:49Z | 21 s |
| cr-pg | 15:57:21Z | 15:57:49Z | 28 s |
