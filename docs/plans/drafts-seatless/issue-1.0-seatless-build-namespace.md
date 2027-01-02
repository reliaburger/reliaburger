Title: A build into a namespace other than `default` is refused by a node without a council seat

**What happens.** `POST /v1/build` checks that the destination's namespace exists before it picks a builder (`src/bun/build_runner.rs`). A node without a council seat looks in an empty copy of the council's state, so it answers 400 "destination pushes to namespace …, which does not exist" for every namespace except `default`.

**Why #3487's fix doesn't cover it.** The other writes go to the leader, which checks them again. A build doesn't: the node that takes the request runs it, or hands it to any node that has Buildah. If that node has no seat either, it refuses in the same way.

**To decide:** ask the leader whether the namespace exists, or send the whole build to the leader. I'd ask, because then the leader doesn't have to run or hand out every build.

**Workaround:** send the build to a council node with `--endpoint`. If that node has no Buildah, the builder has to be a council node too.

**Evidence:** by reading, and listed in #3487 as read, not run. **Not tested.**

Part of #3487.

An agent (Claude) wrote this from reading the code. No human has reviewed it.
