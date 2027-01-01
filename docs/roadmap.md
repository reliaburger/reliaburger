# Reliaburger Roadmap

This page is the high-level plan and status. It stays short on purpose: each
release gets a line or two, its GitHub milestone and the issues or pull
requests that carry the detail. The work itself is tracked in the
[milestones](https://github.com/reliaburger/reliaburger/milestones) and
[issues](https://github.com/reliaburger/reliaburger/issues). Each piece of
work starts with a dated plan in [plans/](plans/), and releases follow the
[release runbook](releasing.md). For the architecture, see the
[whitepaper](whitepaper.md) and the [design documents](design/).

The phase-by-phase roadmap that got us to 0.1.0, with every phase's test-first
detail, is [frozen in the archive](plans/archive/roadmap-to-0.1.0.md), and so
is the [implementation checklist](plans/archive/progress-to-0.1.0.md) that went
with it.

## Releases after 0.1.0

Patch releases (0.1.x) fix and harden without a headline. Each minor release
after that ships one headline feature, with a single exit test that proves it.
Each release goes out when it's ready and verified, with no target date. The
exception is 1.0.0, which we're aiming for at the end of February 2027
([launch plan](plans/2026-12-31-plan-1.0-launch.md)). Until 1.0.0 every release is a development release: an incompatible format
change bumps the compatibility generation and needs a fresh cluster, with no
migration and no feature gate
([compatibility before 1.0.0](releasing.md#compatibility-before-100)).
[What 1.0.0 requires](1.0.md) lists the criteria for the first release that
promises more, each with its issue.

- [x] **0.1.0: the first release.** Released on 29 September 2026: signed
  binaries, a managed three-node laptop cluster from one `curl | sh`, and the
  platform built in phases 1–16 below. The
  [release closure record](qualification/2026-09-27-v0.1.0-release-closure.md)
  lists every candidate, soak run and fix from #196 to the tag, and what was
  carried past it. The limits it ships with are in the
  [documentation](README.md#scope-and-limits).
- [x] **0.1.1: bug fixes.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.1)
  on 30 September 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/1)). A
  full release is expensive, so 0.1.1 took every bug we knew about:
  - [x] the soak follow-ups in [#276](https://github.com/reliaburger/reliaburger/pull/276)
    (departed nodes forgotten, dead nodes listed as dead, the commit in
    versions, the candidate digest in the build log);
  - [x] early-user fixes from [#241](https://github.com/reliaburger/reliaburger/issues/241):
    [#281](https://github.com/reliaburger/reliaburger/issues/281)–[#284](https://github.com/reliaburger/reliaburger/issues/284);
  - [x] UI polish ([#280](https://github.com/reliaburger/reliaburger/issues/280))
    and the two flakes from #277's CI ([#285](https://github.com/reliaburger/reliaburger/issues/285));
  - [x] from the static review ([#258](https://github.com/reliaburger/reliaburger/pull/258)): the
    permission matrix for read routes ([#298](https://github.com/reliaburger/reliaburger/issues/298)) and docs that contradicted
    0.1.0 ([#300](https://github.com/reliaburger/reliaburger/issues/300));
  - [x] a changed ingress host ignored on redeploy ([#307](https://github.com/reliaburger/reliaburger/issues/307)) and log
    forwarders not resuming from the checkpoint ([#308](https://github.com/reliaburger/reliaburger/issues/308));
  - [x] the rest of the static review's defects: snapshots
    ([#291](https://github.com/reliaburger/reliaburger/issues/291)–[#294](https://github.com/reliaburger/reliaburger/issues/294)), GitOps ([#295](https://github.com/reliaburger/reliaburger/issues/295)–[#297](https://github.com/reliaburger/reliaburger/issues/297), [#305](https://github.com/reliaburger/reliaburger/issues/305)) and
    autoscaler `min = 0` ([#299](https://github.com/reliaburger/reliaburger/issues/299));
  - [x] tests that can't fail ([#301](https://github.com/reliaburger/reliaburger/issues/301), [#302](https://github.com/reliaburger/reliaburger/issues/302)) and the open flake
    ([#318](https://github.com/reliaburger/reliaburger/issues/318));
  - [x] further known bugs: the allocation error after a starved deploy
    ([#309](https://github.com/reliaburger/reliaburger/issues/309)), Mayo memory growth over a long soak ([#310](https://github.com/reliaburger/reliaburger/issues/310)), and the rest
    of the milestone ([#314](https://github.com/reliaburger/reliaburger/issues/314), [#322](https://github.com/reliaburger/reliaburger/issues/322), [#331](https://github.com/reliaburger/reliaburger/issues/331), [#333](https://github.com/reliaburger/reliaburger/issues/333), [#335](https://github.com/reliaburger/reliaburger/issues/335));
  - [x] housekeeping: the plans that led to 0.1.0 archived, and this page
    replacing the old implementation checklist.

  The homepage tour was re-recorded against the published install
  ([#317](https://github.com/reliaburger/reliaburger/issues/317)). 0.1.1 changes the state format
  (44 in 0.1.0), so a 0.1.0 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.0](releasing.md#upgrading-from-010)).
- [x] **0.1.2: images.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.2)
  on 1 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/2)):
  - [x] images ([#248](https://github.com/reliaburger/reliaburger/pull/248)): the Go
    demo build in the tour, multi-arch builds and pulls (which removes the
    multi-platform limitation), platforms in `relish images`, a build cache cap,
    Buildah storage pruning and Buildah in the guest image;
  - [x] upgrades and rollbacks that can't succeed refused before a run starts
    ([#339](https://github.com/reliaburger/reliaburger/issues/339), [#350](https://github.com/reliaburger/reliaburger/pull/350));
  - [x] replicas spread over the survivors when a node dies, with healthy ones
    left in place ([#346](https://github.com/reliaburger/reliaburger/issues/346), [#349](https://github.com/reliaburger/reliaburger/pull/349));
  - [x] the pull-through cache holding every platform of a multi-platform
    upstream image, not just the first puller's
    ([#353](https://github.com/reliaburger/reliaburger/issues/353), [#354](https://github.com/reliaburger/reliaburger/pull/354)).

  The homepage tour was re-recorded against the published install, with the
  build, its platforms in `relish images` and the spread after a lost node.
  0.1.2 changes the protocol and state formats (27 and 46 in 0.1.1; 28 and 47
  now), so a 0.1.1 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.1](releasing.md#upgrading-from-011)).
- [x] **0.1.3: agent loop, observability and test quality.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.3)
  on 3 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/4)):
  - [x] an agent loop that's metered and never waits inline on slow work: a
    turn meter, a starvation harness and the inline-await rule, the status
    snapshot, parallel state reads and restarts off the loop, and the last
    long awaits moved out, with the soak failing any turn over 1 s
    ([#351](https://github.com/reliaburger/reliaburger/issues/351), [#352](https://github.com/reliaburger/reliaburger/pull/352), [#355](https://github.com/reliaburger/reliaburger/pull/355), [#357](https://github.com/reliaburger/reliaburger/pull/357));
  - [x] streamed metrics queries, so Mayo and rollup sessions no longer load
    every Parquet file ([#377](https://github.com/reliaburger/reliaburger/issues/377), [#382](https://github.com/reliaburger/reliaburger/pull/382));
  - [x] a "blocked by quota" status for apps the scheduler won't place
    ([#326](https://github.com/reliaburger/reliaburger/issues/326), [#383](https://github.com/reliaburger/reliaburger/pull/383));
  - [x] cross-node views and log streams, part 1 of F07: live logs, deploy
    history, events and jobs answer for the whole cluster, whichever node
    serves them ([#365](https://github.com/reliaburger/reliaburger/issues/365), [#385](https://github.com/reliaburger/reliaburger/pull/385)). Part 2 is [#392](https://github.com/reliaburger/reliaburger/issues/392), in 0.1.4;
  - [x] the agent and API modules split along their ownership boundaries
    (H05, [#319](https://github.com/reliaburger/reliaburger/issues/319), [#394](https://github.com/reliaburger/reliaburger/pull/394), [#396](https://github.com/reliaburger/reliaburger/pull/396));
  - [x] an owner for every ignored test, tested CI job selection and JUnit
    evidence for every suite ([#303](https://github.com/reliaburger/reliaburger/issues/303), [#304](https://github.com/reliaburger/reliaburger/issues/304), [#380](https://github.com/reliaburger/reliaburger/pull/380));
  - [x] a two-voter council's rolling upgrade refused before it starts,
    instead of waiting for good ([#371](https://github.com/reliaburger/reliaburger/issues/371), [#372](https://github.com/reliaburger/reliaburger/pull/372));
  - [x] flakes and bugs: a live instance's pid reported missing after an
    upgrade walk ([#358](https://github.com/reliaburger/reliaburger/issues/358), [#378](https://github.com/reliaburger/reliaburger/pull/378)), the self-upgrade cluster suite run on
    a real four-voter council ([#373](https://github.com/reliaburger/reliaburger/issues/373), [#384](https://github.com/reliaburger/reliaburger/pull/384)), `relish images` columns
    and a single `wtf` builds row ([#375](https://github.com/reliaburger/reliaburger/issues/375), [#379](https://github.com/reliaburger/reliaburger/pull/379)), no double prepare of
    one instance ([#386](https://github.com/reliaburger/reliaburger/issues/386), [#388](https://github.com/reliaburger/reliaburger/pull/388)), retirement waiting out a slow runtime
    and exit codes that say when they're unknown ([#387](https://github.com/reliaburger/reliaburger/issues/387), [#389](https://github.com/reliaburger/reliaburger/issues/389),
    [#391](https://github.com/reliaburger/reliaburger/pull/391)), and the execution fence waiting out a slow network-reference
    read ([#393](https://github.com/reliaburger/reliaburger/issues/393), [#400](https://github.com/reliaburger/reliaburger/pull/400));
  - [x] the installers showing what they're downloading instead of staying
    silent for minutes ([#395](https://github.com/reliaburger/reliaburger/issues/395), [#397](https://github.com/reliaburger/reliaburger/pull/397));
  - [x] data safety: restarting Bun no longer moves a managed-volume app onto
    an empty volume, and `relish wtf` reports an app waiting for its volume's
    node ([#423](https://github.com/reliaburger/reliaburger/issues/423), [#425](https://github.com/reliaburger/reliaburger/pull/425));
  - [x] council recovery without split brain: old voters are fenced on the old
    epoch, snapshots install every entry, recovery keeps the old state until
    the new one is safe, and `relish council status`, a status header line and
    `wtf` findings show the council from any node ([#424](https://github.com/reliaburger/reliaburger/issues/424), [#426](https://github.com/reliaburger/reliaburger/issues/426)–[#430](https://github.com/reliaburger/reliaburger/issues/430),
    [#438](https://github.com/reliaburger/reliaburger/pull/438), [#439](https://github.com/reliaburger/reliaburger/pull/439), [#447](https://github.com/reliaburger/reliaburger/pull/447));
  - [x] audit fixes for the scheduler and the API: capacity reservations held
    between ticks, daemons not crowded out by their own copy, spec changes
    readmitted, stale endpoints expired, `cluster stop` and diagnostics that
    wait for real answers ([#431](https://github.com/reliaburger/reliaburger/issues/431)–[#436](https://github.com/reliaburger/reliaburger/issues/436), [#440](https://github.com/reliaburger/reliaburger/pull/440)–[#445](https://github.com/reliaburger/reliaburger/pull/445));
  - [x] cluster-wide instance ordinals, so three replicas on three nodes are
    `app-0`, `app-1` and `app-2` ([#398](https://github.com/reliaburger/reliaburger/issues/398), [#462](https://github.com/reliaburger/reliaburger/pull/462));
  - [x] the last fixed-timeout awaits off the agent loop, and the flakes and
    turn-budget misses found while qualifying the first 0.1.3 candidates
    ([#419](https://github.com/reliaburger/reliaburger/issues/419), [#422](https://github.com/reliaburger/reliaburger/issues/422), [#448](https://github.com/reliaburger/reliaburger/issues/448), [#450](https://github.com/reliaburger/reliaburger/issues/450), [#456](https://github.com/reliaburger/reliaburger/issues/456), [#461](https://github.com/reliaburger/reliaburger/issues/461), [#420](https://github.com/reliaburger/reliaburger/pull/420), [#421](https://github.com/reliaburger/reliaburger/pull/421),
    [#449](https://github.com/reliaburger/reliaburger/pull/449), [#453](https://github.com/reliaburger/reliaburger/pull/453), [#464](https://github.com/reliaburger/reliaburger/pull/464), [#465](https://github.com/reliaburger/reliaburger/pull/465)).

  The homepage tour was re-recorded against the published install, with
  `relish council status`, the council line in `relish status` and replicas
  numbered across the cluster.
  0.1.3 changes the protocol and state formats (28 and 47 in 0.1.2; 33 and 49
  now), so a 0.1.2 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.2](releasing.md#upgrading-from-012)). 0.1.2's leader
  refuses the upgrade before it records a run.
- [x] **0.1.4: cross-node logs and events, security fixes.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.4)
  on 3 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/8), merge
  train [#474](https://github.com/reliaburger/reliaburger/pull/474)). 0.1.4 is
  part 2 of F07 ([#392](https://github.com/reliaburger/reliaburger/issues/392)),
  security fixes, and the first steps of the operations-security work:
  - [x] separate stderr capture for process workloads
    ([#466](https://github.com/reliaburger/reliaburger/pull/466)) and a
    `--stream` filter ([#467](https://github.com/reliaburger/reliaburger/pull/467));
  - [x] `relish logs --until`, `--instance` and a regular-expression `--grep`
    ([#458](https://github.com/reliaburger/reliaburger/pull/458));
  - [x] a cluster-wide live event stream
    ([#469](https://github.com/reliaburger/reliaburger/pull/469)), which a
    namespace-scoped token can no longer read
    ([#468](https://github.com/reliaburger/reliaburger/pull/468));
  - [x] rollback over the merged history, at the app's scale
    ([#459](https://github.com/reliaburger/reliaburger/pull/459),
    [#489](https://github.com/reliaburger/reliaburger/pull/489)), and the TUI's
    job detail showing the selected node's run
    ([#460](https://github.com/reliaburger/reliaburger/pull/460));
  - [x] decrypted secrets kept out of world-readable runc bundles and deleted
    with the instance ([#475](https://github.com/reliaburger/reliaburger/pull/475));
  - [x] finalising a secret rotation no longer strands the root CA backup
    (F04 R0, [#472](https://github.com/reliaburger/reliaburger/pull/472));
  - [x] audit events naming who minted or revoked a token or rotated the
    secret key (F05 I1, [#473](https://github.com/reliaburger/reliaburger/pull/473));
  - [x] image references with both a tag and a digest, so an unsigned Pickle
    image can't pass for an external one (F03,
    [#455](https://github.com/reliaburger/reliaburger/pull/455)), and the
    plans for F03, F04 and F05 with their decisions
    ([#471](https://github.com/reliaburger/reliaburger/pull/471));
  - [x] CI on every PR into a release's merge train
    ([#486](https://github.com/reliaburger/reliaburger/pull/486)) and a port
    flake ([#488](https://github.com/reliaburger/reliaburger/pull/488)).

  The live-metrics contract, the last item of F07 part 2, moves to F06. 0.1.4
  changes the protocol (33 in 0.1.3; 34 now, for the new audit event kinds),
  so a 0.1.3 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.3](releasing.md#upgrading-from-013)).
  The homepage tour was re-recorded against the published install. The
  [compressed](qualification/2026-10-03-v0.1.4-soak-compressed.md) and
  [full](qualification/2026-10-03-v0.1.4-soak-full.md) soaks found three bugs that 0.1.4 ships
  with and 0.1.5 fixes: consumer syncs over the agent loop's turn budget
  ([#505](https://github.com/reliaburger/reliaburger/issues/505)), a pooled peer connection presenting an expired leaf
  ([#509](https://github.com/reliaburger/reliaburger/issues/509)), and the leader resigning for disk pressure over unexported logs
  ([#510](https://github.com/reliaburger/reliaburger/issues/510)).
- [x] **0.1.5: bug fixes.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.5)
  on 6 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/11), merge
  train [#484](https://github.com/reliaburger/reliaburger/pull/484)). 0.1.5 is the bug-fix release:
  - [x] token list with scope, expiry and last use, and an hourly sweep of
    expired tokens that never removes the last Admin (F05 I2,
    [#483](https://github.com/reliaburger/reliaburger/pull/483));
  - [x] council recovery that keeps its restored tokens, publishes above the
    replaced council's catalogue generation and recovers from a log that was
    never snapshotted ([#477](https://github.com/reliaburger/reliaburger/issues/477)–[#479](https://github.com/reliaburger/reliaburger/issues/479), [#513](https://github.com/reliaburger/reliaburger/pull/513));
  - [x] disk pressure measured on the real disk, and a voter whose Raft core
    stopped on a full disk restarts instead of lagging for good
    ([#480](https://github.com/reliaburger/reliaburger/issues/480), [#510](https://github.com/reliaburger/reliaburger/issues/510), [#516](https://github.com/reliaburger/reliaburger/pull/516));
  - [x] remote backends kept routed when a node stops or rolls its last
    local replica ([#481](https://github.com/reliaburger/reliaburger/issues/481), [#515](https://github.com/reliaburger/reliaburger/pull/515));
  - [x] snapshot commands routed to the node holding the app's volume
    ([#482](https://github.com/reliaburger/reliaburger/issues/482), [#514](https://github.com/reliaburger/reliaburger/pull/514));
  - [x] a retired runc intent scrubbed of decrypted environment values
    ([#476](https://github.com/reliaburger/reliaburger/issues/476), [#512](https://github.com/reliaburger/reliaburger/pull/512));
  - [x] the 0.1.4 soak findings: a consumer sync journals one write a turn
    ([#505](https://github.com/reliaburger/reliaburger/issues/505), [#506](https://github.com/reliaburger/reliaburger/pull/506)), and a peer TLS connection retires when its
    client leaf expires ([#509](https://github.com/reliaburger/reliaburger/issues/509), [#518](https://github.com/reliaburger/reliaburger/pull/518));
  - [x] the codebase audit's 28 fixes ([#528](https://github.com/reliaburger/reliaburger/issues/528)–[#555](https://github.com/reliaburger/reliaburger/issues/555),
    [#556](https://github.com/reliaburger/reliaburger/pull/556)): data safety in volumes, logs, metrics and the registry;
    token scope on batch submission and repository isolation in Pickle;
    ingress, DNS and service-discovery routing; batch, cron and migration
    correctness; config compile, `_defaults.toml`, GitOps and `apply
    --dry-run`; and one behaviour across every entry point;
  - [x] flakes: `flock` guards that unlock on drop, slow-disk scenarios that
    count persists, a spool quota independent of the host disk, warmed fake
    executables and closed scripted connections ([#497](https://github.com/reliaburger/reliaburger/issues/497), [#500](https://github.com/reliaburger/reliaburger/issues/500),
    [#508](https://github.com/reliaburger/reliaburger/issues/508), [#517](https://github.com/reliaburger/reliaburger/issues/517), [#519](https://github.com/reliaburger/reliaburger/issues/519)–[#521](https://github.com/reliaburger/reliaburger/issues/521), [#524](https://github.com/reliaburger/reliaburger/issues/524), [#585](https://github.com/reliaburger/reliaburger/issues/585), [#523](https://github.com/reliaburger/reliaburger/pull/523),
    [#525](https://github.com/reliaburger/reliaburger/pull/525), [#557](https://github.com/reliaburger/reliaburger/pull/557), [#586](https://github.com/reliaburger/reliaburger/pull/586));
  - [x] adopted processes identified by boot-relative clock ticks, so a guest
    clock step can't crash-loop a node, and stale runc records retired instead
    of refused ([#607](https://github.com/reliaburger/reliaburger/issues/607), [#609](https://github.com/reliaburger/reliaburger/pull/609));
  - [x] backported from 0.1.6: a node's first consumer sync after a restart
    takes one slow wait a turn, and every file lock unlocks on drop
    ([#603](https://github.com/reliaburger/reliaburger/issues/603), [#606](https://github.com/reliaburger/reliaburger/issues/606), [#613](https://github.com/reliaburger/reliaburger/issues/613), [#615](https://github.com/reliaburger/reliaburger/pull/615)).

  The self-upgrade fixes for the privileged Linux `oci_crash` flake are in
  too, but that flake isn't proven gone yet, so
  [#526](https://github.com/reliaburger/reliaburger/issues/526) stays open. 0.1.5
  changes the protocol and state formats (34 and 49 in 0.1.4; 40 and 58 now,
  for the token sweep, the audit fixes and boot IDs on instance records), so a
  0.1.4 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.4](releasing.md#upgrading-from-014)).
  The first candidate's 8-hour final tier found a crash loop after a guest
  clock step ([#607](https://github.com/reliaburger/reliaburger/issues/607)); [#609](https://github.com/reliaburger/reliaburger/pull/609) fixed it and the
  release was re-cut. The re-cut passed the
  [staged install](qualification/2026-10-05-v0.1.5-staged-install-apple-silicon.md),
  the [compressed](qualification/2026-10-05-v0.1.5-soak-compressed.md) and
  [full](qualification/2026-10-05-v0.1.5-soak-full.md) soaks and the
  [8-hour final tier](qualification/2026-10-05-v0.1.5-sustained-v02-final.md),
  where the V02 gate passed.
- [x] **0.1.6: operations security.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.1.6)
  on 7 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/12), merge
  train [#616](https://github.com/reliaburger/reliaburger/pull/616)). The rest of the 0.1.4 security
  scope:
  - [x] images bound to a digest at apply, upstream trust rules, and cosign
    signatures checked on upstream images before deploy (F03a,
    [#361](https://github.com/reliaburger/reliaburger/issues/361), [#600](https://github.com/reliaburger/reliaburger/pull/600), [#597](https://github.com/reliaburger/reliaburger/pull/597),
    [#611](https://github.com/reliaburger/reliaburger/pull/611));
  - [x] several CAs per role rotated through Raft, every CA in the set
    trusted by every verifier, `relish ca backup` and `ca verify` for a root
    backup the operator holds, and intermediate rotation signed with that
    backup (F04 R1–R4, [#362](https://github.com/reliaburger/reliaburger/issues/362),
    [#596](https://github.com/reliaburger/reliaburger/pull/596), [#602](https://github.com/reliaburger/reliaburger/pull/602),
    [#598](https://github.com/reliaburger/reliaburger/pull/598), [#610](https://github.com/reliaburger/reliaburger/pull/610));
  - [x] token rotation with a grace period and a 90-day default lifetime, and
    a secret key per namespace (F05 I3–I4,
    [#363](https://github.com/reliaburger/reliaburger/issues/363), [#601](https://github.com/reliaburger/reliaburger/pull/601),
    [#599](https://github.com/reliaburger/reliaburger/pull/599));
  - [x] fixes: a consumer sync's inventory read gets a turn of its own
    ([#603](https://github.com/reliaburger/reliaburger/issues/603), [#605](https://github.com/reliaburger/reliaburger/pull/605)), the Raft
    recovery lock and every other file lock unlock before they close
    ([#606](https://github.com/reliaburger/reliaburger/issues/606), [#613](https://github.com/reliaburger/reliaburger/issues/613),
    [#612](https://github.com/reliaburger/reliaburger/pull/612), [#614](https://github.com/reliaburger/reliaburger/pull/614)), and the quickstart
    guest leaves its clock to Lima's guest agent
    ([#608](https://github.com/reliaburger/reliaburger/issues/608), [#617](https://github.com/reliaburger/reliaburger/pull/617)), and a network
    partition fault waits until every caller is cut instead of skipping the
    ones whose cgroup read ran out of time
    ([#625](https://github.com/reliaburger/reliaburger/issues/625), [#627](https://github.com/reliaburger/reliaburger/pull/627));
  - [x] CI lints macOS with one Clippy pass ([#595](https://github.com/reliaburger/reliaburger/pull/595)), and
    the plan for keyless cosign and Sigstore bundles (F03c,
    [#620](https://github.com/reliaburger/reliaburger/pull/620)).

  Worker key separation (F03b), root rotation and restore (F04 R5–R7),
  per-app audiences (F05 I5–I6) and keyless cosign (F03c,
  [#619](https://github.com/reliaburger/reliaburger/issues/619)) follow later. 0.1.6
  changes the protocol and state formats (40 and 58 in 0.1.5; 46 and 63 now,
  for digest-bound images, the CA set and its rotation, token rotation and
  namespace keys), so a 0.1.5 cluster can't roll to it:
  recreate the cluster ([upgrading from 0.1.5](releasing.md#upgrading-from-015)).
  The security work comes before real fleets in 0.3.0. The candidate passed the
  [staged install](qualification/2026-10-06-v0.1.6-staged-install-apple-silicon.md),
  the [compressed](qualification/2026-10-06-v0.1.6-soak-compressed.md) and
  [full](qualification/2026-10-06-v0.1.6-soak-full.md) soaks and the
  [8-hour final tier](qualification/2026-10-06-v0.1.6-sustained-v02-final.md),
  where the V02 gate passed.
- [x] **0.2.0: "A million jobs".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.0)
  on 16 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/3), merge
  train [#725](https://github.com/reliaburger/reliaburger/pull/725), audit
  [#674](https://github.com/reliaburger/reliaburger/issues/674)). One-off jobs,
  cron, deployment hooks and task arrays share one durable lifecycle, with
  resource admission beside apps and accepted outcomes that survive a leader
  change:
  - [x] compact task arrays, a template and a count rather than a record per
    task ([#266](https://github.com/reliaburger/reliaburger/pull/266), #588);
  - [x] the common job lifecycle (#638, [#642](https://github.com/reliaburger/reliaburger/pull/642),
    [plan](plans/archive/2026-10-07-plan-common-job-lifecycle.md),
    [qualification](qualification/2026-10-07-common-jobs/README.md));
  - [x] fresh, shared and host executors, and the timed throughput scenarios in
    `relish bench` ([#654](https://github.com/reliaburger/reliaburger/pull/654),
    #639, #640, [raw results](qualification/2026-10-09-timed-job-scenarios/README.md));
  - [x] the audit's 0.2.0 findings (#675 to #691): API authorisation holes
    closed, host-path sources gated, namespaces isolated by default with egress
    allowlists, bounded job storage, fair shares across namespaces, leader
    dispatch at scale, job leases counted in app placement, per-definition job
    history, job metrics and failure alerts, a durable audit log
    (`relish audit`) and a signed upgrade path; and every known flake fixed;
  - [x] the exit gate (decision D18-C): #668's list, on at least three nodes,
    at 1,158 accepted successes a second or more (100 million a day) plus
    headroom (12 hours rather than #668's 24, the maintainer's decision), with concurrent apps, several resource profiles, worker and
    leader loss, delayed messages and disk faults, run by
    `scripts/release/qualify-jobs-sustained.sh --tier final`
    ([#686](https://github.com/reliaburger/reliaburger/issues/686)).
    Candidate 8 passed it at 4,600 a second
    ([record](qualification/2026-10-17-v0.2.0-job-qualification.md), [closure](qualification/2026-10-16-v0.2.0-release-closure.md),
    [release log](release-log.md#020-a-million-jobs)).

  Resident model workers ([#641](https://github.com/reliaburger/reliaburger/issues/641))
  follow later. 0.2.0 changes the cluster's formats (jobs live in the
  council), so a 0.1.6 cluster can't roll to it: recreate the cluster
  ([upgrading from 0.1.6](releasing.md#upgrading-from-016)). The September
  plan is [archived](plans/archive/2026-09-28-plan-million-jobs.md).
  [Chapter 17](book/17-a-million-jobs.md).
- [x] **0.2.1: cluster safety.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.1)
  on 21 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/16)). The
  bug-fix release after 0.2.0, as 0.1.5 was: the data-loss and availability
  bugs the 10 October audit found that predate jobs. It's the first release on
  the shorter gate, one 8-hour jobs final in place of separate V02 and job
  finals ([#991](https://github.com/reliaburger/reliaburger/issues/991)).
  Candidate 9 passed it
  ([record](qualification/2026-10-21-v0.2.1-job-qualification.md), [closure](qualification/2026-10-21-v0.2.1-release-closure.md),
  [release log](release-log.md#021-cluster-safety)), with slow agent-loop
  turns from fsync'd discovery journal writes accepted as known issues
  ([#1255](https://github.com/reliaburger/reliaburger/issues/1255),
  [#1266](https://github.com/reliaburger/reliaburger/issues/1266)). It ships
  with RUSTSEC-2026-0381 to -0383, which 0.2.0 has too
  ([#1269](https://github.com/reliaburger/reliaburger/issues/1269)); both are
  fixed in 0.2.2. 0.2.1 changes the cluster's formats, so a 0.2.0 cluster
  can't roll to it: recreate the cluster
  ([upgrading from 0.2.0](releasing.md#upgrading-from-020)).
- [x] **0.2.2: UX polish.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.2)
  on 25 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/15),
  [plan](plans/archive/2026-10-16-plan-0.2.2-ux-patch.md)). The
  CLI review pass ([#522](https://github.com/reliaburger/reliaburger/issues/522)),
  with `relish events`, Kubernetes import and export fidelity, chaos for jobs
  and task arrays, demos, examples and doc fixes, and no more Intel macOS build
  ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)). Candidate 4
  passed the gate
  ([record](qualification/2026-10-25-v0.2.2-job-qualification.md), [closure](qualification/2026-10-25-v0.2.2-release-closure.md),
  [release log](release-log.md#022-ux-polish)), with four slow agent-loop turns
  in host disk stalls accepted by the maintainer; the two writes behind them
  move off the loop in 0.2.3
  ([#1263](https://github.com/reliaburger/reliaburger/issues/1263),
  [#1340](https://github.com/reliaburger/reliaburger/issues/1340)). It ships
  with RUSTSEC-2026-0387 under a reviewed exception
  ([#1318](https://github.com/reliaburger/reliaburger/pull/1318)), which 0.2.3
  removes. 0.2.2 changes the cluster's formats, so a 0.2.1 cluster can't roll
  to it: recreate the cluster
  ([upgrading from 0.2.1](releasing.md#upgrading-from-021)).
- [x] **0.2.3: two billion a day.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.3)
  on 28 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/17),
  [plan](plans/archive/2026-10-20-plan-0.2.3.md)). One node runs 14,917
  host-job tasks a second and three run 29,350
  ([record](qualification/2026-10-27-v0.2.3-candidate-throughput/README.md)),
  and one real 24-hour day on three nodes counted 1,807,742,226: 1.81 billion
  against the 2 billion target, above the 1 billion floor, accepted by the
  maintainer ([day run](qualification/2026-10-28-v0.2.3-day-run.md)). Plus the
  CI, soak and test follow-ups from the CI and test efficiency plan. Candidate
  1 passed the gate
  ([closure](qualification/2026-10-28-v0.2.3-release-closure.md),
  [release log](release-log.md#023-two-billion-a-day)), with one slow
  `upgrade_verify` turn in a host disk stall accepted by the maintainer
  ([#1381](https://github.com/reliaburger/reliaburger/issues/1381)). The day
  run's slow turn was fixed in 0.2.4
  ([#1419](https://github.com/reliaburger/reliaburger/issues/1419)); its
  memory growth ([#1417](https://github.com/reliaburger/reliaburger/issues/1417))
  turned out to be glibc keeping free memory after log queries, levelling off
  in the 0.2.8 day run
  ([record](qualification/2026-11-14-v0.2.8-memory-run.md)); its full disk
  ([#1418](https://github.com/reliaburger/reliaburger/issues/1418)) was
  capture files the log store had already saved, reclaimed since 0.2.4
  ([#1479](https://github.com/reliaburger/reliaburger/pull/1479)), and from
  0.3.0 every soak with the job campaign fails a node whose instance storage
  passes 64 MiB ([#2048](https://github.com/reliaburger/reliaburger/pull/2048)). It ships
  with the `zstd` 0.13 advisories under a reviewed exception
  ([#1367](https://github.com/reliaburger/reliaburger/pull/1367)). 0.2.3 keeps
  0.2.2's formats, the first release to do so, and a 0.2.2 cluster rolled onto
  it in place on 29 October
  ([record](qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md),
  [#1444](https://github.com/reliaburger/reliaburger/issues/1444)).
- [x] **0.2.4: extension points.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.4)
  on 30 October 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/19),
  [research](plans/archive/2026-10-19-research-extension-points.md),
  [plan](plans/archive/2026-10-23-plan-0.2.4.md)). One missing
  feature shouldn't rule Reliaburger out, and the answer isn't CRDs or
  webhooks. Policies stored in the council (CEL deny, warn and audit,
  fill-only defaults, `relish policy audit`) on the one apply path that
  `relish apply` and GitOps share; sidecars, stop hooks and gated runtime
  knobs; an exec secret provider; templates that expand to ordinary apps, and
  a contract for running your own controller, with
  [Chapter 18](book/18-bending-without-forking.md) to explain them. The exit
  test, four common policies, a template and a controller on a real cluster,
  passes ([#1126](https://github.com/reliaburger/reliaburger/issues/1126)).
  Also a restarting node keeps its replicas
  ([#1449](https://github.com/reliaburger/reliaburger/issues/1449)), and the
  soak gates on a job-start SLO
  ([#1400](https://github.com/reliaburger/reliaburger/issues/1400)) and checks
  the council's history for linearizability. Candidate 1 passed the full gate
  ([closure](qualification/2026-10-30-v0.2.4-release-closure.md),
  [release log](release-log.md#024-extension-points)): the 8-hour jobs final
  ran 6,899.6 accepted jobs a second against the 1,390 target, with a
  job-start p99 of 32 ms over 137 million quiet tasks
  ([record](qualification/2026-10-30-v0.2.4-job-qualification.md)). Both fast
  tiers first failed on a harness bug, a p99 judged on 20 samples
  ([#1485](https://github.com/reliaburger/reliaburger/issues/1485)), and pass
  with the fixed checker. It ships with the `zstd` 0.13 advisories under the
  exception 0.2.3 took, which 0.3.0 dropped once zstd 0.13.4 patched them
  ([record](qualification/2026-11-12-dependency-exceptions.md)); moving
  DataFusion to arrow 60 stays open
  ([#1366](https://github.com/reliaburger/reliaburger/issues/1366)).
  The profile after the tag found 0.2.4 4.5% faster on host jobs than 0.2.3
  ([record](qualification/2026-10-30-v0.2.4-profile/README.md)). The 24-hour
  memory run failed at hour 21 when the Mac lost its forwards to the VMs; up
  to hour 20 it found no slowdown and Bun's memory levelling off
  ([record](qualification/2026-10-30-v0.2.4-day-run.md)). What's still open
  moved to 0.2.5 and 0.3.0. 0.2.4
  changes the cluster's formats, so a 0.2.3 cluster can't roll to it:
  recreate the cluster
  ([upgrading from 0.2.3](releasing.md#upgrading-from-023)).
- [x] **0.2.5: bugs an outside evaluation found.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.5)
  on 3 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/27),
  [plan](plans/archive/2026-10-31-plan-0.2.5.md)). A patch release for the
  product bugs that an external evaluation of 0.2.0
  ([#1080](https://github.com/reliaburger/reliaburger/pull/1080)) found and
  that were still on `main`, and the stale `relish logs --tail` that 0.2.4's
  day run found ([#1493](https://github.com/reliaburger/reliaburger/issues/1493)).
  Spare nodes also join as Raft learners up to the council cap
  ([#1494](https://github.com/reliaburger/reliaburger/pull/1494)). Candidate 1
  passed the full gate but for one 1,077 ms `health_tick` turn in the 8-hour
  final, on a Mac that logged thermal emergencies that night, which the
  maintainer accepted as a host stall
  ([closure](qualification/2026-11-03-v0.2.5-release-closure.md),
  [release log](release-log.md#025-bugs-an-outside-evaluation-found)).
  0.2.5 changes the cluster's formats, so a 0.2.4 cluster can't roll to it:
  recreate the cluster
  ([upgrading from 0.2.4](releasing.md#upgrading-from-024)).
- [x] **0.2.6: the rest of the evaluation's bugs, and setup over SSH.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.6)
  on 6 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/28),
  [plan](plans/archive/2026-11-03-plan-0.2.6.md)). What 0.2.5 left of [#1477](https://github.com/reliaburger/reliaburger/issues/1477)
  (secure clusters past the council cap) and
  [#1500](https://github.com/reliaburger/reliaburger/issues/1500) (delete then
  re-apply on real multi-node runc), `relish setup --ssh` for clusters on
  Linux machines you already have
  ([#1529](https://github.com/reliaburger/reliaburger/issues/1529)), the S3
  and Apple Container tests in CI
  ([#1534](https://github.com/reliaburger/reliaburger/issues/1534),
  [#1535](https://github.com/reliaburger/reliaburger/issues/1535)), and the
  known flakes. #1500 closed as not reproduced in 60 cycles; #1535 and the
  flakes moved to 0.2.7. Candidate 2 passed the full gate, the first on the
  Mac Studio, but for two failures in the 8-hour final that the maintainer
  accepted as known issues: a refused partition fault
  ([#1601](https://github.com/reliaburger/reliaburger/issues/1601)) and one
  1,232 ms compaction turn
  ([#1606](https://github.com/reliaburger/reliaburger/issues/1606))
  ([closure](qualification/2026-11-06-v0.2.6-release-closure.md),
  [release log](release-log.md#026-the-rest-of-the-evaluations-bugs-and-setup-over-ssh)).
  0.2.6 moves the protocol, so a 0.2.5 cluster can't roll to it: recreate
  the cluster ([upgrading from 0.2.5](releasing.md#upgrading-from-025)).
- [x] **0.2.7: "Built for humans and their agents".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.7)
  on 7 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/29),
  [plan](plans/archive/2026-11-04-plan-0.2.7.md)). The read-only half of the AI SRE
  work, brought forward from 0.4.2: a JSON-only `relish agent` command family
  over the exact source the binary was built from, a patch-and-try loop on a
  throwaway cluster, redacted reports a human posts, `relish mcp`, an agent
  page and "With your agent" getting started on the website, and the loop
  that turns agent sessions into fixes released in days. No LLM inside `bun`.
  Exit test: Claude Code with a read-only token diagnoses three Smoker
  scenarios and finds a planted Reliaburger bug in the source
  ([#1093](https://github.com/reliaburger/reliaburger/issues/1093)). It
  passed on 6 November
  ([record](qualification/2026-11-06-v0.2.7-exit-test.md)). Candidate 1
  passed the full gate but for one 1,215 ms journal turn in the 8-hour final,
  which the maintainer accepted as a known issue
  ([#1707](https://github.com/reliaburger/reliaburger/issues/1707), still
  open in 0.2.8; [closure](qualification/2026-11-07-v0.2.7-release-closure.md),
  [release log](release-log.md#027-built-for-humans-and-their-agents)). The
  agent debugging recording
  ([#1678](https://github.com/reliaburger/reliaburger/issues/1678)) follows
  the tag. 0.2.7 keeps 0.2.6's cluster formats, so a 0.2.6 cluster can roll
  onto it in place
  ([upgrading from 0.2.6](releasing.md#upgrading-from-026)).
- [x] **0.2.8: "Agents you can trust, built faster".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.2.8)
  on 12 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/30),
  [plan](plans/archive/2026-11-07-plan-0.2.8.md)). Agent changes become proposals a
  person or a policy approves and can undo, behind short leases
  ([#1682](https://github.com/reliaburger/reliaburger/issues/1682),
  [#1686](https://github.com/reliaburger/reliaburger/issues/1686)), with
  `relish verify`, `relish timeline`, a one-screen `relish status` and
  `relish gym run` beside them; and a faster loop for us, from macOS CI that
  builds only `relish` to candidates that reuse `main`'s CI. Candidates 1 and
  2 each failed a tier on a product bug
  ([#1849](https://github.com/reliaburger/reliaburger/issues/1849),
  [#1853](https://github.com/reliaburger/reliaburger/issues/1853),
  [#1857](https://github.com/reliaburger/reliaburger/issues/1857)), and
  candidate 3 passed the full gate clean, with no known issue found by the
  gate ([closure](qualification/2026-11-11-v0.2.8-release-closure.md),
  [release log](release-log.md#028-agents-you-can-trust-built-faster)).
  0.2.8 changes the cluster formats, so a 0.2.7 cluster starts afresh
  ([upgrading from 0.2.7](releasing.md#upgrading-from-027)).
- [x] **0.3.0: "Bare metal in an hour".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.0)
  on 20 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/6),
  [plan](plans/archive/2026-10-01-plan-appliance-product.md),
  research and spikes in [#218](https://github.com/reliaburger/reliaburger/pull/218)
  and [#259](https://github.com/reliaburger/reliaburger/pull/259)). The
  appliance OS (our own mkosi image on Ubuntu 26.04), `relish netboot` and
  claiming machines over the LAN, signed OS builds with A/B updates (built
  weekly once v0.3.0 is out),
  and the quickstart guest on Ubuntu 26.04. The claim flow is designed so the
  fleet control plane can extend it later. Alongside it: WebSocket drain
  parity (F08, [#369](https://github.com/reliaburger/reliaburger/issues/369),
  by [#1661](https://github.com/reliaburger/reliaburger/pull/1661)). Two of
  the acceptance gates 0.1.0 didn't close (below) missed it: V01 passed later
  on the 0.3.2 Wyse lab, and the V02 leftovers moved to 0.3.3.
  Exit test: three Dell Wyse 3040s from power-on to a cluster
  ([#407](https://github.com/reliaburger/reliaburger/issues/407), now in
  0.3.3), which runs on the release's artefacts in parallel with it: the
  maintainer chose not to hold the tag for it. Candidate 4 passed the full gate but for one
  catalogue deploy that stalled for its 5-minute deadline after a disk fault
  in the 8-hour final, accepted as a known issue
  ([#2128](https://github.com/reliaburger/reliaburger/issues/2128), in 0.3.1;
  [closure](qualification/2026-11-20-v0.3.0-release-closure.md),
  [release log](release-log.md#030-bare-metal-in-an-hour)). 0.3.0 changes
  the cluster formats, so a 0.2.8 cluster starts afresh
  ([upgrading from 0.2.8](releasing.md#upgrading-from-028)).
- [x] **0.3.1: gate follow-ups.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.1)
  on 21 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/33)).
  A patch release: what 0.3.0's gate and freeze left, from a soak schedule
  that always overlaps a runc job with a power-off
  ([#2105](https://github.com/reliaburger/reliaburger/issues/2105)) to stop
  hooks on node shutdown
  ([#2118](https://github.com/reliaburger/reliaburger/issues/2118)), the
  first Wyse lab's fixes, and a terminal UI you can act from. Candidate 1
  passed the full gate but for two settles in the 8-hour final that waited
  on `relish wtf` counting a crash loop per app, accepted as a known issue
  ([#2197](https://github.com/reliaburger/reliaburger/issues/2197), fixed in
  0.3.2); #2128's cause is still unproven
  ([closure](qualification/2026-11-21-v0.3.1-release-closure.md),
  [release log](release-log.md#031-gate-follow-ups)). 0.3.1 keeps 0.3.0's
  cluster formats, so a 0.3.0 cluster rolls onto it in place.
- [x] **0.3.2: Wyse lab fixes.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.2)
  on 23 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/34)).
  A patch release: the Wyse 3040 lab's fixes that need a new appliance
  image, such as boot logs over the network
  ([#2149](https://github.com/reliaburger/reliaburger/issues/2149)),
  `allow_from` enforced on every node
  ([#2216](https://github.com/reliaburger/reliaburger/issues/2216)) and
  containers reaching other nodes from a node that publishes no port
  ([#2219](https://github.com/reliaburger/reliaburger/issues/2219)), the fix
  for #2197, and a node page and scaling in the terminal UI. Candidate 1
  passed the full gate clean, with no known issue accepted; #2128's cause is
  still unproven
  ([closure](qualification/2026-11-23-v0.3.2-release-closure.md),
  [release log](release-log.md#032-wyse-lab-fixes)). 0.3.2 moves the wire
  protocol from 60 to 61, so a 0.3.1 cluster starts afresh
  ([upgrading from 0.3.1](releasing.md#upgrading-from-031)).
- [x] **0.3.3: loose ends before outside testers.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.3)
  on 27 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/36)).
  A patch release before outside testers arrive: the bugs they would see,
  Buildah on the appliance
  ([#2144](https://github.com/reliaburger/reliaburger/issues/2144)), a
  first appliance console
  ([#2150](https://github.com/reliaburger/reliaburger/issues/2150)), boot
  logs you can turn on and off from `relish`
  ([#2149](https://github.com/reliaburger/reliaburger/issues/2149)) and a
  context that falls over to another node
  ([#2241](https://github.com/reliaburger/reliaburger/issues/2241)).
  Candidate 1 passed the full gate (the agent loop changed) clean, with no
  known issue accepted; the quiet macOS upgrade-node loop passed 115 of 115
  for the V02 leftovers
  ([#287](https://github.com/reliaburger/reliaburger/issues/287), in
  0.3.4). The Wyse lab didn't run on the candidate: the maintainer chose to
  release without it, and its exit test
  ([#407](https://github.com/reliaburger/reliaburger/issues/407)) runs on
  the release's artefacts, in 0.3.4
  ([closure](qualification/2026-11-27-v0.3.3-release-closure.md)). 0.3.3
  keeps 0.3.2's cluster formats, so a 0.3.2 cluster rolls onto it in place
  ([upgrading from 0.3.2](releasing.md#upgrading-from-032)).
- [x] **0.3.4: the November code audit.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.4)
  on 30 November 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/37)).
  A patch release with the findings of the
  [November 2026 code audit](https://github.com/reliaburger/reliaburger/issues/2364)
  of the 0.3.3 train: 157 issues, 2 Critical and 13 High among them, from a
  control plane that can wedge itself to docs that disagree with the binary.
  It also carries what 0.3.3 left open: the V02 leftovers
  ([#287](https://github.com/reliaburger/reliaburger/issues/287)) and
  #2128's registry stall
  ([#2128](https://github.com/reliaburger/reliaburger/issues/2128)).
  Candidate 2 passed the full gate with one accepted host stall: a single
  agent-loop turn of 1,073 ms in the 8-hour jobs final, on code unchanged
  since 0.3.3
  ([#2565](https://github.com/reliaburger/reliaburger/issues/2565));
  candidate 1's build failed on a test too slow under coverage
  ([closure](qualification/2026-11-29-v0.3.4-release-closure.md)). The Wyse
  lab didn't run before the release: the maintainer chose to release
  without it, and its exit test
  ([#407](https://github.com/reliaburger/reliaburger/issues/407)) moves to
  0.3.5. The appliance console
  ([#2150](https://github.com/reliaburger/reliaburger/issues/2150)) stays
  open. 0.3.4 moves the wire protocol from 61 to 62 and the state format
  from 76 to 77, so a 0.3.3 cluster starts afresh ([upgrading from 0.3.3](releasing.md#upgrading-from-033)).
- [x] **0.3.5: "Proof".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.5)
  on 4 December 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/39)).
  Agent-guided setup and teardown over SSH, the gym as a public benchmark any
  agent can run against Reliaburger and k3s, a worked-examples gallery and a
  lite profile for 1 GiB machines. The benchmark's results, and with them the
  published agent comparison with Kubernetes, are still to come
  ([#1679](https://github.com/reliaburger/reliaburger/issues/1679)). Candidate 2 passed the full gate
  with two accepted agent-loop turns, one in each jobs soak, of 1,061 ms and
  1,221 ms against the 1 s budget
  ([#2565](https://github.com/reliaburger/reliaburger/issues/2565), closed
  by the blocking-call rule that shipped in 0.3.5); candidate 1's build failed on a dependency yanked after
  the freeze
  ([closure](qualification/2026-12-03-v0.3.5-release-closure.md)). The Wyse
  lab's exit test
  ([#407](https://github.com/reliaburger/reliaburger/issues/407)) passed on
  0.3.5's wave 8a build, and S6's verdict is go
  ([record](qualification/2026-11-20-wyse-3040.md)). 0.3.5 moves the wire
  protocol from 62 to 63 and the state format from 77 to 78, so a 0.3.4
  cluster starts afresh
  ([upgrading from 0.3.4](releasing.md#upgrading-from-034)).
- [x] **0.3.6: reliability and the everyday tools.** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.3.6)
  on 12 December 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/40)).
  The train that was going to be 0.4.0 shipped as 0.3.6, so 0.4.0 keeps its
  headline (maintainer, 6 December 2026). It carries the fixes the freeze
  and the soak rehearsals found, a release gate that exercises about 30 more
  features ([plan](plans/2026-12-05-plan-soak-coverage.md)), and four
  everyday tools: interactive `relish exec`
  ([#710](https://github.com/reliaburger/reliaburger/issues/710)),
  `relish port-forward` ([#2111](https://github.com/reliaburger/reliaburger/issues/2111)),
  `relish import` for Compose files
  ([#2110](https://github.com/reliaburger/reliaburger/issues/2110)), and
  `relish cluster export` and `import` to carry a cluster's configuration
  across a format bump
  ([#2108](https://github.com/reliaburger/reliaburger/issues/2108)). One
  candidate passed the full gate, with three agent-loop turns over the 1 s
  budget and a stale log tail accepted for 0.3.6 and fixed in 0.4.0
  ([#2924](https://github.com/reliaburger/reliaburger/issues/2924),
  [#2726](https://github.com/reliaburger/reliaburger/issues/2726),
  [#2926](https://github.com/reliaburger/reliaburger/issues/2926);
  [closure](qualification/2026-12-11-v0.3.6-release-closure.md)). 0.3.6
  moves the state format from 78 to 79, so a 0.3.5 cluster starts afresh
  ([upgrading from 0.3.5](releasing.md#upgrading-from-035)).
- [ ] **Positioning**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/38)).
  Docs only, with no versioned release: everything ships by merging to
  `main`. Who the site speaks to, claims that carry their caveats, a features
  page reviewed against the release, pages that can't go stale, a cloud
  walkthrough, 1.0 criteria and a place to talk. Its first wave has merged;
  the rest runs beside 0.4.0.
- [x] **0.4.0: "The front door".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.0)
  on 18 December 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/13)). ACME certificates for the ingress ([#1667](https://github.com/reliaburger/reliaburger/issues/1667),
  [plan](plans/archive/2026-11-06-plan-f08-acme.md)), an ingress address that fails
  over between nodes on bare metal ([#2109](https://github.com/reliaburger/reliaburger/issues/2109)), and TCP and exec health checks
  with startup, readiness and restart told apart ([#634](https://github.com/reliaburger/reliaburger/issues/634)). Exit
  test: on three bare-metal nodes with no load balancer, a public hostname
  serves a trusted certificate and keeps answering when the node that held
  the address is switched off. Alongside: agent-guided setup
  to Beta ([#2557](https://github.com/reliaburger/reliaburger/issues/2557)) and the lite profile in 1 GiB of RAM ([#2561](https://github.com/reliaburger/reliaburger/issues/2561)). The
  [0.4.x review](plans/2026-11-19-review-0.4.x.md) of 19 November 2026 put
  planned maintenance first; on 4 December 2026 the maintainer swapped 0.4.0
  and 0.4.1. The [positioning review](plans/2026-11-30-plan-positioning.md)
  named the main reader: a small team with a coding agent and no platform
  engineer, on a few machines or VPSs. Missing ACME certificates and an
  address that fails over hold that team back more than missing drain does.
  Interactive exec, port-forward, Compose import and the configuration
  export were planned here too; on 6 December 2026 they moved to 0.3.6 with
  the rest of the train. The third candidate passed the full gate, with one
  agent-loop turn over the 1 s budget accepted for 0.4.0 and fixed in 0.4.1
  ([#3012](https://github.com/reliaburger/reliaburger/issues/3012);
  [closure](qualification/2026-12-17-v0.4.0-release-closure.md)), and the
  failover address moved and failed over within its budgets on the Wyse
  lab; #2109 stays open for the Wyse exit test. 0.4.0 moves the protocol
  from 63 to 64 and the state format from 79 to 80, so a 0.3.6 cluster
  starts afresh ([upgrading from 0.3.6](releasing.md#upgrading-from-036)).
- [x] **0.4.1: "Planned maintenance".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.1)
  on 25 December 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/7),
  [plan](plans/archive/2026-12-06-plan-0.4.1.md),
  [review](plans/2026-11-19-review-0.4.x.md),
  [move plan](plans/2026-10-09-plan-container-migration.md)). Take a node down
  without taking its apps down: one cordon record ([#2106](https://github.com/reliaburger/reliaburger/issues/2106)), `relish cordon`,
  `drain` and `uncordon` ([#656](https://github.com/reliaburger/reliaburger/issues/656)), a drain that spends each app's
  availability budget and honours its stop hooks, sidecars included
  ([#1315](https://github.com/reliaburger/reliaburger/issues/1315)), cold moves that carry volumes ([#657](https://github.com/reliaburger/reliaburger/issues/657)) and
  explicit volume retirement ([#2121](https://github.com/reliaburger/reliaburger/issues/2121)), a retirement deadline that
  follows a long stop ([#1309](https://github.com/reliaburger/reliaburger/issues/1309)), and 0.3.0's rolling OS update waiting
  on a real drain ([#661](https://github.com/reliaburger/reliaburger/issues/661)). Alongside: one cluster-wide rollout budget
  ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)), what small nodes pay to write and book-keep
  ([#2628](https://github.com/reliaburger/reliaburger/issues/2628), [#2621](https://github.com/reliaburger/reliaburger/issues/2621), [#2209](https://github.com/reliaburger/reliaburger/issues/2209)), peer pulls of large
  images ([#2773](https://github.com/reliaburger/reliaburger/issues/2773)), the leader at 1,000 nodes ([#2605](https://github.com/reliaburger/reliaburger/issues/2605)), eBPF pins a
  stopped node leaves behind ([#3033](https://github.com/reliaburger/reliaburger/issues/3033)) and a retried deploy that
  replaces its never-healthy replicas in place ([#2951](https://github.com/reliaburger/reliaburger/issues/2951)).
  Exit test: a rolling OS update of three appliance nodes under load, where a
  volume app keeps every acknowledged write and moves once, replicated apps
  never drop below their budget, and no instance dies without its stop hook.
  On three Wyse 3040s an OS rollout drained each node before its reboot with
  a six-replica app never below six, and three cold moves of volume apps
  lost no acknowledged write. An OS rollout doesn't move volumes, so "moves
  once" didn't apply, and #661 stays open for 0.4.2. The gate passed on its second
  rehearsal and the candidate's own fast tiers, with the jobs final's one
  `memory_high`, a soak placing too much on one node, accepted as a harness
  artefact ([#3223](https://github.com/reliaburger/reliaburger/issues/3223);
  [closure](qualification/2026-12-25-v0.4.1-release-closure.md)). It ships
  with a drain that waits on a replica with nowhere to go as a known issue
  ([#3218](https://github.com/reliaburger/reliaburger/issues/3218), fixed in
  0.4.2). 0.4.1 moves the protocol from 64 to 65 and the state format from
  80 to 81, so a 0.4.0 cluster starts afresh
  ([upgrading from 0.4.0](releasing.md#upgrading-from-040)).
- [x] **0.4.2: "When a node dies".** [Released](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2)
  on 31 December 2026
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/22),
  [plan](plans/2026-12-11-plan-0.4.2.md)). A volume app survives losing its node: a standby copy of the
  volume on a second node and failover with a stated data-loss window
  ([#2114](https://github.com/reliaburger/reliaburger/issues/2114)), restore from the object store onto any node ([#2115](https://github.com/reliaburger/reliaburger/issues/2115)),
  recovery rehearsals ([#632](https://github.com/reliaburger/reliaburger/issues/632)) and resilience intent ([#631](https://github.com/reliaburger/reliaburger/issues/631)).
  Asynchronous copies only; replicated storage stays a non-goal. Exit test:
  power off the node running an unreplicated PostgreSQL, and it serves again
  from another node having lost no more than its stated interval. The
  standby reuses 0.4.1's volume transfer: it's a cold move's pre-sync that
  never cuts over. On 7 December 2026 the maintainer put it ahead
  of plugging into a team's tools, now 0.4.7. On three Wyse 3040s, with the home's power lead pulled, the
  PostgreSQL served again from its standby 159 s later having lost about
  135 s of writes against a `max_loss` of 5 minutes, and a home cut off by
  its network cable stopped its own apps 43 s later, with no second writer
  ([exit test](qualification/2026-12-30-v0.4.2-exit-test.md)). The gate
  passed on a nightly of the train and the candidate's own runs, with the
  new soak lanes on probation
  ([closure](qualification/2026-12-31-v0.4.2-release-closure.md)). It ships
  with a restore shortly after a failover that can pick a cut-off home's
  stale archive as a known issue
  ([#3367](https://github.com/reliaburger/reliaburger/issues/3367), fixed
  in 0.4.3). 0.4.2 moves the protocol from 65 to 66 and the state format
  from 81 to 82, so a 0.4.1 cluster starts afresh
  ([upgrading from 0.4.1](releasing.md#upgrading-from-041)).
- [ ] **0.4.3: "Verdicts in a second"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/41),
  [plan](plans/2026-12-29-plan-after-0.4.2.md)). Next after 0.4.2. On 29
  December 2026 the maintainer reordered what follows it around coding agents:
  they diagnose as well on k3s as on Reliaburger, and fail at trying a fix and
  confirming it. 0.4.3 shortens the wait. A deploy answers when the cluster
  knows, not at the next poll; `apply --wait` names a failing health check
  while it fails; `relish build` builds for the architectures the cluster has;
  and `relish apply --build --wait` gives one verdict. The loop is measured
  first, and that sets the target. Alongside: the open bugs and flakes, the
  failover address on the Wyses ([#2109](https://github.com/reliaburger/reliaburger/issues/2109)) and ACME renewal against Let's
  Encrypt staging ([#2979](https://github.com/reliaburger/reliaburger/issues/2979)). Exit test: on a three-node quickstart, a
  one-line change to a small app gets its verdict in under 1 s at the median
  and 2 s at p95, unless the measurement changes the target.
- [ ] **0.4.4: "Changes that prove themselves"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/42),
  [plan](plans/2026-12-29-plan-after-0.4.2.md#044-changes-that-prove-themselves)).
  A change carries a check: the cluster measures the app before and after,
  answers `held`, `failed` or `inconclusive`, and undoes a change that fails.
  A check can also inject a fault, so a change has to hold while a replica is
  killed or a database is slow. Planned for 1.0.0, so its design starts now.
  The smaller 0.4.5 below ships in the same release.
- [ ] **0.4.5: "Your own copy"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/43),
  [plan](plans/2026-12-29-plan-after-0.4.2.md#045-your-own-copy)).
  `relish fork` makes a private copy of a namespace with an expiry, started
  from seed data and stand-in secrets, which an agent may change freely once
  that has passed a security review. Everywhere else an agent still only
  proposes. Copies of production's data come later. A
  [smaller version](plans/2026-12-29-plan-after-0.4.2.md#what-goes-into-100)
  goes into 0.4.4, and so into 1.0.0, as Beta if it's ready by 22 January 2027.
- [ ] **0.4.6: "Stronger walls"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/20),
  [research](plans/2026-10-19-research-vm-runtime.md)). A `vm` runtime: change
  an app to `runtime = "vm"` and it runs as a Linux VM on Cloud Hypervisor,
  from the same OCI image, scheduled on the same hosts as containers, with
  service discovery, logs, exec, secrets, volumes and egress rules
  ([#1176](https://github.com/reliaburger/reliaburger/issues/1176)) working as they do for runc. It comes after 1.0.0
  (maintainer, 1 January 2027); its spikes start before. Exit test: one Redis config switches from runc to vm on
  the quickstart and keeps its data, discovery, logs, exec and health checks.
- [ ] **0.4.7: "Plug into what you have"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/18),
  [research](plans/2026-10-18-research-ai-sre.md)). What 0.2.7 and 0.2.8 left
  of the AI SRE milestone, which turned out to be about connecting to the
  tools a team already runs: OpenTelemetry export ([#1091](https://github.com/reliaburger/reliaburger/issues/1091)),
  Alertmanager-compatible webhooks ([#1089](https://github.com/reliaburger/reliaburger/issues/1089)), custom alert rules
  ([#1773](https://github.com/reliaburger/reliaburger/issues/1773)), a Prometheus endpoint and remote-write ([#2113](https://github.com/reliaburger/reliaburger/issues/2113)), log
  patterns in Ketchup ([#1087](https://github.com/reliaburger/reliaburger/issues/1087)), the timeline's second half ([#1084](https://github.com/reliaburger/reliaburger/issues/1084)), a
  remote MCP endpoint ([#1092](https://github.com/reliaburger/reliaburger/issues/1092)), agent token limits ([#1082](https://github.com/reliaburger/reliaburger/issues/1082)), and OIDC login for people ([#2112](https://github.com/reliaburger/reliaburger/issues/2112)). No LLM
  inside `bun`. The last of the 0.4.x series.
- [ ] **After 0.4.0: book v2 and the full CLI tour.** Book v2: a distilled
  rewrite alongside v1; v1 keeps collecting until then. The rewrite reads
  properly from beginning to end: it cuts the fluff, keeps the design
  narrative, the first-use Rust explanations and the lessons, and folds
  material that was bolted onto earlier chapters later back into place
  ([#311](https://github.com/reliaburger/reliaburger/issues/311)). Alongside
  it, the website gets a full CLI walkthrough (a second recorded tour that
  exercises every `relish` command) and a searchable command reference on the
  landing page that ctrl-F can find, generated from the CLI
  ([#315](https://github.com/reliaburger/reliaburger/issues/315)).
- [ ] **1.0.0**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/32),
  [criteria](1.0.md)). The first release that promises compatibility, so a
  cluster no longer starts afresh across releases
  ([plan](plans/2026-12-31-plan-upgrades-across-formats.md)), and the first
  whose promises are published with what we did to break them
  ([plan](plans/2026-12-31-plan-torture-report.md)). The candidate is due on
  29 January 2027, and 1.0.0 from 12 February. It needs 0.4.2 and 0.4.3. 0.4.4 is planned in, and a
  small 0.4.5 as Beta if it's ready by 22 January; 0.4.6 and 0.4.7 follow it
  (maintainer, 1 January 2027). VMs that move, live moves, GPUs, LLMs and groups follow it too.
- [ ] **VMs that move** (after 1.0.0, no version yet;
  [milestone](https://github.com/reliaburger/reliaburger/milestone/21),
  [research](plans/2026-10-19-research-vm-runtime.md)). VM apps go through the
  0.4.1 move plan, cold and by snapshot, which is how an app keeps its memory
  across a move. Until then a cold move covers planned maintenance.
- [ ] **Live moves** (after 1.0.0, no version yet;
  [milestone](https://github.com/reliaburger/reliaburger/milestone/14),
  [plan](plans/2026-10-09-plan-container-migration.md#050-live-moves)). Moves
  that keep established connections within a stated pause, for VM apps:
  workload-owned addresses ([#662](https://github.com/reliaburger/reliaburger/issues/662)), the VMM's pre-copy ([#1185](https://github.com/reliaburger/reliaburger/issues/1185)), and
  PostgreSQL keeping an open transaction across a move with the source
  switched off afterwards ([#664](https://github.com/reliaburger/reliaburger/issues/664)). It happens only if the
  network-ownership spike (S11) passes; otherwise it comes off this page.
- [ ] **1.1.0: "GPUs"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/23),
  [research](plans/2026-10-11-research-llm-workloads.md#060-gpus)). GPUs as
  devices with identities: per-device placement for apps and jobs, CDI
  injection, topology inside a node, shared memory and memlock, a driver and
  CUDA compatibility check, GPU health that cordons on errors, per-container
  GPU metrics, `relish gpus` and existing MIG instances as devices. GPUs, LLMs,
  GPU dev environments and groups come after 1.0 (maintainer, 7 December
  2026). It takes
  F01 ([#359](https://github.com/reliaburger/reliaburger/issues/359)) from "Later". Exit test: a tensor-parallel
  vLLM and a fine-tune share an eight-GPU node with their own devices, and an
  injected GPU fault cordons the node within two minutes.
- [ ] **1.2.0: "LLMs"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/24),
  [research](plans/2026-10-11-research-llm-workloads.md#070-llms)). From a
  model name to an OpenAI-compatible endpoint: `[model.*]` and
  `relish model run`, weights as OCI artifacts in Pickle with resumable peer
  pulls and placement next to them, startup and generate-based readiness,
  inference-aware routing in Wrapper, autoscaling on engine metrics and scale
  to zero, API keys and token limits. Exit test: peer-loaded replicas start at
  least five times faster than the first, prefix routing doubles shared-prefix
  throughput, and a model scales to zero and back.
- [ ] **1.2.1: GPU dev environments**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/25),
  [research](plans/2026-10-11-research-llm-workloads.md#071-gpu-dev-environments)).
  A GPU container over SSH or VS Code with a persistent home and an idle
  timeout. It needs a command name other than `relish dev`: `relish dev start`
  already restarts a stopped contributor dev cluster.
- [ ] **1.3.0: "Groups"**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/26),
  [research](plans/2026-10-11-research-llm-workloads.md#080-groups)).
  Multi-node work as one unit: all-or-nothing placement with ranks, roles,
  topology domains, RDMA, checkpoint-aware restarts, hot spares and health
  checks around every run. Exit test: a two-node fine-tune survives a dead
  node on a spare within five minutes, and a verl RL job runs as one group.
- [ ] **Pipelines** (no milestone or version yet;
  [research](plans/2026-10-11-research-llm-workloads.md#090-pipelines)).
  Jobs that wait for jobs (all of, element by element, or a success ratio),
  partial success, a Python client and OpenAPI spec, an Airflow provider and
  a Nextflow executor in this repository, and an OpenAI-compatible batch API
  over resident model workers ([#641](https://github.com/reliaburger/reliaburger/issues/641)). Exit test: Nextflow and
  Airflow each run a three-stage pipeline through a node failure. No issues
  yet: the maintainer revisits it after 1.3.0 ships.
- [ ] **Fair share** (no milestone or version yet;
  [research](plans/2026-10-11-research-llm-workloads.md#0100-fair-share)).
  Queues with weighted, decaying fair share, backfill, priority classes and
  preemption with grace periods, node selectors for arrays, retries by
  failure kind, and usage by queue. Exit test: an under-share team gets its
  half of a flooded cluster within a minute, and no service loses a replica.
  No issues yet: the maintainer revisits it after 1.3.0 ships.
- [ ] **Later**
  ([milestone](https://github.com/reliaburger/reliaburger/milestone/9)). The
  fleet control plane ([#265](https://github.com/reliaburger/reliaburger/pull/265)); rootless
  clusters (F02, [#360](https://github.com/reliaburger/reliaburger/issues/360));
  PromQL and the full metrics architecture (F06,
  [#364](https://github.com/reliaburger/reliaburger/issues/364)); bandwidth
  faults (F09, [#366](https://github.com/reliaburger/reliaburger/issues/366));
  the remaining Kubernetes translations (F11,
  [#368](https://github.com/reliaburger/reliaburger/issues/368)); the Apple runtime's return (F10, [#367](https://github.com/reliaburger/reliaburger/issues/367)); container checkpoint moves by CRIU ([#658](https://github.com/reliaburger/reliaburger/issues/658), [#663](https://github.com/reliaburger/reliaburger/issues/663)), parked
  unless VM snapshots fail their spike; cloud images, UEFI and ISOs for VM
  apps ([#1179](https://github.com/reliaburger/reliaburger/issues/1179)–[#1184](https://github.com/reliaburger/reliaburger/issues/1184)); gVisor for
  hosts without KVM ([#1186](https://github.com/reliaburger/reliaburger/issues/1186));
  Windows Server guests
  ([#1187](https://github.com/reliaburger/reliaburger/issues/1187)); and, for
  LLMs, an external endpoint picker ([#1232](https://github.com/reliaburger/reliaburger/issues/1232)),
  disaggregated prefill and decode ([#1233](https://github.com/reliaburger/reliaburger/issues/1233)), LoRA adapters
  from Pickle ([#1234](https://github.com/reliaburger/reliaburger/issues/1234)), AMD GPUs
  ([#1235](https://github.com/reliaburger/reliaburger/issues/1235)) and GB200 compute domains
  ([#1236](https://github.com/reliaburger/reliaburger/issues/1236)).

## Known gaps

What's still missing, with its issue where one exists. The
[whitepaper](whitepaper.md) describes the full vision; this page tracks only
what's shipped and what's scheduled.

- **Acceptance gates 0.1.0 didn't close.** V01, the live catalogue on three
  independent runc nodes
  ([#286](https://github.com/reliaburger/reliaburger/issues/286)), missed
  0.3.0 and passed on three Wyse 3040s running 0.3.2 on 23 November 2026
  ([lab record](qualification/2026-11-20-wyse-3040.md)). The V02 leftovers
  ([#287](https://github.com/reliaburger/reliaburger/issues/287)) closed in
  [0.3.4](https://github.com/reliaburger/reliaburger/milestone/37): the
  snapshot uploader passed 20 of 20 power cuts on Btrfs
  ([record](qualification/2026-11-23-power-cut-volumes.md),
  [#2227](https://github.com/reliaburger/reliaburger/pull/2227)), the
  `v02-loops` bounds, first
  [recorded](qualification/2026-11-12-v02-loops-bounds.md) on 12 November,
  passed the quiet macOS upgrade-node rerun 115 of 115 on 26 November
  ([record](qualification/2026-11-26-v02-upgrade-node-macos.md)), and every
  lane, the macOS ones included, has a bound from the quiet run on the 0.3.4
  train on 28 November
  ([record](qualification/2026-11-28-v02-loops-local.md)). V04, the cold installs on Linux x86_64
  and arm64
  ([#288](https://github.com/reliaburger/reliaburger/issues/288)), passed on
  the published 0.2.8 on 12 November 2026: a ready cluster in a median 84.8 s
  and 83.2 s ([record](qualification/2026-11-12-v04-cold-installs-linux.md)).
  Intel macOS left V04 when 0.2.2 dropped its build: 0.2.1 is the last release
  with `relish-macos-x86_64`
  ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)).
- **Missing capabilities F01–F11**, one issue each, placed in
  [0.1.3](https://github.com/reliaburger/reliaburger/milestone/4) (F07 part 1, landed),
  [0.1.4](https://github.com/reliaburger/reliaburger/milestone/8) (F07 part 2
  and the first steps of F03–F05, landed),
  [0.1.5](https://github.com/reliaburger/reliaburger/milestone/11) (F05 I2, landed),
  [0.1.6](https://github.com/reliaburger/reliaburger/milestone/12) (F03a,
  F04 R1–R4, F05 I3–I4, landed),
  [0.3.0](https://github.com/reliaburger/reliaburger/milestone/6) (F08's
  WebSocket drain and proxy headers, landed),
  [0.4.0](https://github.com/reliaburger/reliaburger/milestone/13) (F08's
  ACME certificates, [#1667](https://github.com/reliaburger/reliaburger/issues/1667)),
  [0.4.1](https://github.com/reliaburger/reliaburger/milestone/7) (F10's
  volume retirement, [#2121](https://github.com/reliaburger/reliaburger/issues/2121)) and
  [Later](https://github.com/reliaburger/reliaburger/milestone/9) (F02,
  F06, F09, F11, the rest of F03–F05, and F10's Apple runtime). F01
  ([#359](https://github.com/reliaburger/reliaburger/issues/359)) moves to
  [1.1.0](https://github.com/reliaburger/reliaburger/milestone/23).
- **Whitepaper design ahead of the binary.** The [whitepaper](whitepaper.md)
  marks each of these as planned where it describes them: the hierarchical
  reporting tree, resource-aware council selection, per-app rollups and remote-read
  ([#364](https://github.com/reliaburger/reliaburger/issues/364));
  keyless cosign ([#619](https://github.com/reliaburger/reliaburger/issues/619));
  fully leader-coordinated rollouts
  ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)), static builds
  ([#1774](https://github.com/reliaburger/reliaburger/issues/1774)) and Raft
  snapshot encryption ([#1775](https://github.com/reliaburger/reliaburger/issues/1775)).
- **Custom alert rules.** Each node evaluates four built-in rules; you can't
  define your own yet ([#1773](https://github.com/reliaburger/reliaburger/issues/1773), planned for 0.4.7).
- **Scale beyond three nodes.** Every release is soaked on three nodes. The
  [hollow-node record](qualification/2026-10-28-hollow-nodes.md) found limits
  at 500 and 1,000 nodes
  ([#1411](https://github.com/reliaburger/reliaburger/issues/1411),
  [#1412](https://github.com/reliaburger/reliaburger/issues/1412),
  [#1413](https://github.com/reliaburger/reliaburger/issues/1413)); after
  0.3.5's fixes, what's left at 1,000 is the leader's tail
  ([#2633](https://github.com/reliaburger/reliaburger/issues/2633), in
  Later).
- **Known bugs and flakes.** The bugs the 10 October audit
  ([#674](https://github.com/reliaburger/reliaburger/issues/674)) found outside
  jobs were fixed in [0.2.1](https://github.com/reliaburger/reliaburger/milestone/16)
  and [0.2.2](https://github.com/reliaburger/reliaburger/milestone/15); any open
  flake is in the [known flakes register](flakes.md)
  ([#318](https://github.com/reliaburger/reliaburger/issues/318)).

## How we got to 0.1.0

Every phase below is done. Each produced (or updated) a book chapter; the
[frozen roadmap](plans/archive/roadmap-to-0.1.0.md) has each phase's tests and
milestone, and the [frozen checklist](plans/archive/progress-to-0.1.0.md) has
the item-by-item history.

- [x] **Phase 1: Foundation.** Single-node container lifecycle, health checks, the Relish CLI. [Chapter 1](book/01-hello-container.md).
- [x] **Phase 2: Cluster formation.** SWIM gossip, Raft council, the Meat scheduler, reporting tree. [Chapter 2](book/02-finding-friends.md).
- [x] **Phase 2.1: Dev cluster.** `relish dev` multi-node clusters for testing. [Chapter 2](book/02-finding-friends.md).
- [x] **Phase 3: Networking.** eBPF service discovery, DNS, Wrapper ingress. [Chapter 3](book/03-talking-to-each-other.md).
- [x] **Phase 4: Security.** PKI, mTLS, secrets, join tokens. [Chapter 4](book/04-trust-no-one.md).
- [x] **Phase 5: Storage and registry.** Pickle OCI registry, volumes, snapshots. [Chapter 5](book/05-where-the-images-live.md).
- [x] **Phase 6: Observability.** Mayo metrics, Ketchup logs, Brioche dashboard, alerts. [Chapter 6](book/06-watching-everything.md).
- [x] **Phase 7: GitOps and deployments.** Lettuce, rolling deploys, Kubernetes import. [Chapter 7](book/07-ship-it.md).
- [x] **Phase 8: Advanced.** Smoker chaos, process workloads, batch jobs. [Chapter 8](book/08-breaking-things-on-purpose.md).
- [x] **Phase 9: User experience.** Blue-green deploys, autoscaling, migration. [Chapter 9](book/09-the-full-package.md).
- [x] **Phase 10: Advanced security.** Workload identity, image signing, token management. [Chapter 10](book/10-locking-it-down.md).
- [x] **Phase 11: Advanced observability.** Hierarchical aggregation, full Brioche, log export. [Chapter 11](book/11-eyes-everywhere.md).
- [x] **Phase 11b: Review and tying the loose ends.** Wiring the library-only subsystems into the binaries.
- [x] **Phase 12: Optimisations.** nftables maps, P2P downloads, compression, caching. [Chapter 12](book/12-squeezing-every-drop.md).
- [x] **Phase 12b: Correctness, security and convergence.** Six tiers (12b.1–12b.6) from the post-Phase-12 review; plans in the [archive](plans/archive/).
- [x] **Phase 13: Relish TUI.** [Chapter 13](book/13-a-room-with-a-view.md).
- [x] **Phase 14: Self-upgrade.** Rolling, signed binary replacement with rollback. [Chapter 14](book/14-changing-the-tyres.md).
- [x] **Phase 15: Testing, benchmarking and diagnostics.** `relish test`, `bench`, `wtf`, `path`; hardening passes 15a and 15b. [Chapter 15](book/15-ready-for-production.md).
- [x] **UX track.** `relish setup`, `manual`, `source` and the README.
- [x] **Phase 16: Post-Phase-15 audit.** Truthfulness and hardening across code, manual and book.
- [x] **0.1.0 release work.** The codebase completion plan (C01–C60), static review fixes, the V02 soak and the signed release ([closure record](qualification/2026-09-27-v0.1.0-release-closure.md)).

## Future (v2)

Deferred beyond the 0.x releases; the whitepaper (§22) has the reasoning and
the [frozen roadmap](plans/archive/roadmap-to-0.1.0.md#future-v2) the detail:
TPM sealing of the master secret, native Vault and cloud secret manager
integrations (exec secret providers arrived in 0.2.4), multi-cluster
federation (Franchise, which doesn't schedule batch work across clusters),
IPv6, GPU sharing beyond pre-partitioned MIG instances
(time-slicing, MPS, changing MIG layouts) and a PromQL-to-SQL compatibility
layer.
