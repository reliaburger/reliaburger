# A Room with a View

You can learn a lot about a cluster by asking it one question at a time. `relish status` tells you what is running. `relish nodes` shows membership. `relish logs -f web` follows one stream. This works, but investigating a wobbling deployment turns into a small collection of terminals and a surprising amount of typing.

So we gave Relish a room with a view.

Running `relish` with no subcommand now opens an interactive terminal interface (TUI). `relish tui` does the same thing explicitly. The ordinary subcommands remain useful for scripts, CI and precise queries. The TUI is for the moment when you want to look around.

## Owning the terminal

A terminal application temporarily changes the terminal it inherited. It enables raw mode, where key presses arrive immediately, and enters the alternate screen, the separate buffer used by programmes such as `less` and `vim`. If we leave either setting behind, the user's shell looks broken. That is a rather impolite failure mode.

`TerminalGuard` owns this temporary state:

```rust
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}
```

`Drop` is Rust's deterministic clean-up hook. It resembles a destructor in C++ and covers the job you might give `defer` in Go or a `finally` block in Python. When a value leaves scope, Rust calls its `drop` method. Early returns and `?` still pass through it.

Panics need one extra precaution. A panic hook restores the terminal before chaining to the previous hook, so the panic message appears on a normal screen. We don't call `process::exit` from the TUI because that would skip destructors entirely. The unexciting clean-up code is doing important work.

What if there's no terminal to own? Run `relish` from a pipe, a cron job or an AI agent's shell and `enable_raw_mode` fails with `Device not configured (os error 6)`, which tells you nothing about what to do next; where it gets further, the reader waits for keys that will never come. So `tui::run`, `manual::run` and `source::run` each start with `FullScreen::require_terminal()` (#1569), which asks `std::io::IsTerminal` about stdin and stdout and refuses with an error naming the plain-output command to run instead. `IsTerminal` is a trait the standard library implements for `Stdin`, `Stdout` and files, so `std::io::stdin().is_terminal()` only compiles once the trait is in scope with `use std::io::IsTerminal;`. That's a Rust rule worth knowing: a trait's methods are invisible until you import the trait, even on a type you already have. The decision itself is a pure `check_terminal(interactive: bool)`, so the unit tests don't need a terminal, and a test in `tests/suite/relish_cli.rs` runs the real binary with stdin from `/dev/null` and a 20-second deadline, so a reader that hangs fails the test instead of stalling the run.

## Immediate-mode rendering

Ratatui uses immediate-mode rendering. On every frame we describe the whole screen from the current state. There is no persistent tree of mutable widgets and no DOM to reconcile.

The event loop draws at most ten frames per second:

```rust
let mut tick = tokio::time::interval(Duration::from_millis(100));
tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

tokio::select! {
    _ = tick.tick() => {
        app.now_epoch = unix_now();
        terminal.draw(|frame| views::render(frame, &app))?;
    }
    // input and data arms omitted
}
```

`Layout` divides a `Rect` into the header, current view and status bar. Each view borrows `&TuiApp` and produces text for its section. Borrowing matters here: renderers can read the state, but the type system prevents them from quietly changing it.

Ten complete redraws per second sound wasteful until you remember the scale. Even a large terminal contains only a few thousand cells. Ratatui also computes a diff before writing escape sequences, so unchanged cells stay put.

## One loop, one owner

The TUI has several sources of work: keyboard input, a render timer, HTTP polling and WebSocket streams. We could put the state behind `Arc<Mutex<TuiApp>>` and let every task edit it. That would spread ordering rules across the programme and make rendering race with updates. Fun for all the wrong reasons.

Instead, one task owns `TuiApp`. Background tasks send `Msg` values through a bounded Tokio channel:

```rust
pub enum Msg {
    Key(KeyEvent),
    Resize(u16, u16),
    Tick,
    Data(DataUpdate),
    Stream(StreamItem),
}
```

The reducer applies one message at a time. When it needs I/O, it queues an `Effect`, such as `RefreshAll` or `OpenLogStream`. The event loop drains those requests after the state transition. This keeps the reducer deterministic and lets tests drive it with synthetic key events.

The arrangement is the Rust version of “share memory by communicating”. Ownership makes the slogan concrete: only the event-loop task has `&mut TuiApp`.

## Traits without boxes

The screen doesn't care whether its data came from Bun or a fixture. `DataProvider` captures that boundary:

```rust
pub trait DataProvider: Send + Sync + 'static {
    fn status(
        &self,
    ) -> impl Future<Output = Result<Vec<InstanceStatus>, ProviderError>> + Send;

    // nodes, jobs, events, metrics and streams follow
}
```

An `impl Future` return means “some concrete future type chosen by the implementation”. We use the provider through generics rather than `Box<dyn DataProvider>`. Async methods are not generally object-safe in the same way ordinary trait methods are: the concrete future has a compiler-generated type. Generics let the compiler monomorphise the loop for `HttpDataProvider` or `MockDataProvider`, just as it does for `BunAgent<G: Grill>`.

The mock returns fixed timestamps and canned cluster shapes immediately. The real provider wraps `BunClient`. Both feed the same reducer.

## Views as enums

Navigation is a `Vec<View>`:

```rust
pub enum View {
    Dashboard,
    Apps,
    AppDetail {
        app: String,
        namespace: String,
        tab: DetailTab,
    },
    Nodes,
    Events,
    Logs {
        app: Option<(String, String)>,
    },
    // ...
}
```

The vector is a stack. Opening a detail pushes a value; Escape pops it. The dashboard stays at the bottom, so `q` there quits while `q` in a detail view goes back.

An enum models a closed set of alternatives. Rust requires an exhaustive `match`, so adding a view forces us to decide how rendering and navigation handle it. There is no base widget class and no stringly typed route name to misspell.

`DetailTab` is another enum with six variants. It derives `Copy` because it is a small value with no owned data. Cycling a tab computes the next variant and queues any effect that the new tab needs.

Tab and Shift-Tab cycled the tabs from day one. In the Wyse lab, though, the first thing people pressed was →, and nothing happened, so the tabs looked stuck. Now ← and → map to the same `KeyAction::PreviousTab` and `NextTab`, which is one `|` in a `match` arm (`KeyCode::Tab | KeyCode::Right`): a pattern that matches either value, like stacking two `case` labels in C or Go. A line under the tab bar says `←/→ or Tab: switch tabs`, and the help view lists both keys, since it renders the `KEYBINDINGS` table in `keys.rs`, next to the `match` that maps the keys. The arrows were free in this view: ↑ and ↓ move a list's selection, and nothing used ← or →.

## What just happened?

Before this phase Bun had logs, deploy history and metrics, but no honest cluster event feed. The TUI needed one, so we added the smallest useful store.

`EventStore` keeps 1,024 `ClusterEvent` values in a `VecDeque`. A deque supports efficient insertion at the back and removal from the front, which is exactly a ring buffer's workload. Sequence numbers increase for the lifetime of the Bun process. The store is deliberately in memory: restarting Bun clears the history.

Every recorded event also goes to a Tokio `broadcast` channel. A broadcast sender gives each subscriber its own receiver. A slow receiver can lag behind the fixed channel capacity; the WebSocket handler treats `Lagged` as “skip what you missed and continue”, not as a permanent disconnect.

The agent emits deploy, restart, unhealthy, stop, job-completed and job-failed events. Node membership and alert transitions live outside the agent task, so they remain deferred. We say that plainly rather than inventing data.

The new `/v1/jobs` endpoint followed the same rule. It exposed the supervisor's raw state, restart count and age, and didn't manufacture a cron schedule or a duration that the supervisor never stored. Since 0.2.0 it reads the leader's task arrays instead, because that's where every job lives now (Chapter 17), and the web dashboard shows the same runs and schedules in its job card (Chapter 11).

## Upgrading the connection

HTTP polling is a good fit for tables. The TUI refreshes cluster lists every five seconds and app metrics every two seconds while the Metrics tab is visible. Logs and events need lower latency, so they use WebSockets.

A WebSocket begins as an HTTP GET with upgrade headers. That first request passes through the same bearer-token middleware as the other protected API routes. Axum then hands the upgraded connection to a task that forwards log lines or serialised events.

The existing command-line log follower still uses Server-Sent Events (SSE). SSE is simple and one-way, which suits `relish logs -f`. WebSockets give the TUI one streaming mechanism for logs and events, plus a clean way to notice that the client has gone away. There is no prize for replacing a working endpoint merely to make the architecture diagram tidier.

## Streams that survive

Networks fail. The provider's stream loop reports `StreamDown`, waits five seconds and reconnects until its `CancellationToken` fires. A successful reconnect sends `StreamUp` and clears the banner.

Cancellation tokens form a tree. The session token stops every background task. Each log view gets a child token; opening another log stream cancels the previous child without ending event streaming or polling.

Both the message channel and server-side log channel are bounded. Bounded channels provide backpressure: when a consumer falls behind, producers wait instead of growing memory forever. The on-screen log history has a separate 10,000-line cap. Old lines fall off the front.

## The colon key

Pressing `:` opens a small command palette. Its language is intentionally tiny:

```text
:apps
:nodes
:jobs
:events
:logs [app]
:routes
:search
:help
:quit
```

`split_whitespace` is enough of a parser. This phase keeps the palette navigation-only, so it cannot quietly become an alternative shell with a second command-dispatch implementation.

Search is similarly modest. It scans cached apps, nodes, jobs, routes and event messages case-insensitively. Prefix matches sort first. We didn't add a fuzzy-matching crate because substring matching solves the current problem and is easy to explain.

## The first key that changes something

For its first year the TUI only looked. The Wyse lab changed that twice in
one release. `k` kills one instance, through Smoker's existing fault API
(see "Killing from the Instances tab" below). And the maintainer wanted to
press `+` on an app and get another replica (#2176). That one had no API at
all: replicas lived in the app's spec, and only `relish apply` changed the
spec.

The interesting question isn't the key. It's what happens after. Say the
file says `replicas = 1`, you scale to 3, and next week somebody runs
`relish apply app.toml`. Should the cluster keep 3 or go back to 1?

Kubernetes answers "it depends". `kubectl scale` writes the live object, and
the next `kubectl apply` of a manifest that sets `replicas` writes it back;
leave `replicas` out of the manifest and the scale sticks. GitOps tools then
spot the difference and either revert it or learn to ignore it. That's three
behaviours, chosen by whether a field is absent from a file.

We picked one. A scale is an ordinary spec write, and the file wins. The new
`POST /v1/scale/{app}/{namespace}` handler reads the app's stored spec from
the council, sets `replicas`, and hands that one-app config to the same
`cluster_apply` that `relish apply` uses. Policy, owners, agent leases, the
audit record and the Raft write come along for free. There's no second
number hiding beside the spec, so `relish apply --dry-run` against the file
shows the app as changed until someone decides which count is right. Drift
you can see beats drift you can't.

Here's the heart of it:

```rust
let Some(spec) = desired.apps.get(app_id) else {
    return Err((StatusCode::NOT_FOUND, format!("there's no app {app_id} to scale")));
};
if let Some(refusal) = spec.scale_refusal(replicas) {
    // zero is `relish stop`; an autoscaled app and a daemon set have no
    // count to set
}
let mut spec = spec.clone();
spec.replicas = crate::config::Replicas::Fixed(replicas);
```

`desired.apps.get` returns `Option<&AppSpec>`, a borrow into the council's
snapshot. We can't change something we only borrowed, so `spec.clone()`
makes our own copy first; the compiler would refuse `spec.replicas = ...` on
the borrow. `let ... else` is the Rust way to say "bind this or leave": the
`else` block must end the function (here with `return`), so after it `spec`
is known to exist.

`scale_refusal` lives on `AppSpec` and returns `Option<ScaleRefusal>`, a
four-variant enum. An agent's `relish agent propose scale` (Chapter 19)
calls the same method, so a person and an agent are refused for exactly the
same things, each with its own wording.

The fourth variant, `TooMany`, came from the November 2026 audit (#2368).
`replicas` is a `u32`, so `relish scale web --replicas 4000000000` used to
commit. The leader then planned four billion replicas in memory and died,
and so did each leader elected after it, because they all read the same
desired state. A count above `MAX_REPLICAS` (ten thousand) is now refused
in three places that share the one constant: `relish apply` and `relish
lint` (`validate_app`), the scale handler, and a scale proposal. The
`Replicas` deserialiser doesn't enforce it. If it did, desired state that
already held a larger count would fail to load, and you couldn't scale it
back down.

Two smaller decisions are worth a sentence each. We re-apply the *stored*
spec, whose images are already bound to digests, so a scale never quietly
pulls a newer image behind a moving tag. And the body may carry
`current_replicas`, borrowed from `kubectl scale --current-replicas`: the
scale is refused when the spec's count is no longer the one you saw.

A third decision was a bug first. The handler used to finish the copy with
`spec.namespace = Some(app_id.namespace.clone())`, so the one-app config
landed in the right namespace. It looks harmless, and for an app whose file
says `namespace = "shop"` it is. But most files name no namespace. Their
stored spec holds `namespace: None`, which means `default`, and the scale
wrote `Some("default")` over it. Same meaning, different value. A rollout
tells versions apart by `rollout_fingerprint` (Chapter 7), a hash of the
spec with the count and ordinals set aside, and `None` and
`Some("default")` hash differently. So the first exit test of `relish
drain` saw `relish scale ctl --replicas 5` roll all three running replicas,
node by node, about 40 seconds each, and bring them back as `ctl-g2-0`: a
second generation of a version nobody had changed. With the leader's
rollout record of 0.4.1 (#1776, Chapter 7) it got worse: the leader ran the
scale as a whole cluster rollout, and the new replicas waited their turn in
it. The bug shipped in
0.3.2 with the scale handler itself and hid for a month, because every
scale test named a namespace in its file. `relish set env` had copied the
line; there it only showed when the change changed nothing.

The fix keeps the stored field unless it disagrees with the app's key:

```rust
pub(super) fn keep_stored_namespace(spec: &mut AppSpec, namespace: &str) {
    if spec.namespace.as_deref().unwrap_or("default") != namespace {
        spec.namespace = Some(namespace.to_string());
    }
}
```

`as_deref()` turns the `Option<String>` we own into an `Option<&str>`
borrowing from it, so `unwrap_or("default")` can supply a string literal
without allocating. `&mut AppSpec` is a mutable borrow: the caller keeps
the spec and lends us the right to change it. In Go you'd pass a pointer,
and nothing would say whether the function writes through it.

`Option` is doing what we asked of it. "Not set" and "set to the default"
are two values, and that's right for a file a person wrote. A hash of the
spec sees two values too, and that's the trap: once you compare
representations, every writer has to preserve the one it read. The test
`a_scale_of_an_app_with_no_namespace_in_its_file_keeps_its_version` holds
the handler to it, and the cluster test
`a_scale_leaves_the_running_replicas_alone` checks what you'd check by
hand: the replicas that stay keep their instance ids and their pids, up
and down.

In the TUI, `+` and `-` on the Instances tab don't do anything straight
away. They fill `scale_prompt`, an `Option<ScalePrompt>`, and the next key
answers it:

```rust
if self.scale_prompt.is_some() {
    self.answer_scale_prompt(key);
} else if self.confirm_kill.is_some() {
    self.handle_confirm_kill_key(key);
} else if self.palette.is_some() {
    // ...
```

Putting the questions first means `q` says no instead of leaving the view, so
you can't back out of a view with a question still hanging. The two
questions are separate `Option` fields rather than one, because each holds
a different thing to act on; since an open question swallows every key,
they can never both be open. Only `y` pushes
an `Effect::Scale`, carrying the count the question showed as
`current_replicas`. The question says "from 2 to 3", so 3 mustn't land on top
of someone else's 5. The count comes from `/v1/diagnostics/apps`, what the
spec asks for, not from how many instances happen to be running. The
reducer stays pure: it never makes the HTTP call, it only asks for one.

## Testing a screen

Ratatui's `TestBackend` renders into an in-memory cell buffer. Tests render at 120 by 40 cells, concatenate the visible symbols and compare the result with an Insta snapshot. Styles are excluded deliberately. Changing a warning colour shouldn't rewrite twenty files.

Fixture time is fixed at `1_750_000_000`. Renderers never call `SystemTime::now()`, so ages and clock values don't drift between runs. This is dependency injection in its smallest form: `now_epoch` is ordinary state.

Reducer tests press synthetic `KeyEvent` values and inspect the view stack or pending effects. Integration tests run a real ProcessGrill agent and API on an ephemeral port, fetch through `HttpDataProvider`, render with `TestBackend`, and exercise WebSocket replay for events and logs. They don't need a pseudo-terminal. Raw-mode correctness stays concentrated in the small RAII guard.

Snapshots are useful only when somebody reads them. A changed snapshot is a review artefact, not a rubber stamp.

## Setting the table

Everything so far assumed a running node. A newcomer doesn't have one. Until now the honest install instructions were "clone the repository, build it, read the docs until the config makes sense". That's a poor first five minutes, so Relish also grew `relish setup`: one guided command that finds or installs `bun`, asks a handful of questions and writes a starter `reliaburger.toml`.

The interesting part is how little new machinery it needed. Phase 14 built a complete pipeline for getting trustworthy binaries onto a machine: release metadata fetching, dual Ed25519 signature verification, and the `BinaryStore` with its atomic symlink swap. Setup reuses all of it. A fresh install is just an upgrade with no previous version, staged into `~/.reliaburger/bin` through exactly the code path a live node uses to replace itself. One deliberate difference: there is no node.toml yet, so no operator signing key exists, and setup verifies the embedded release signature only. That's the same trust an air-gapped upgrade gets. And if a node is already running, setup refuses to swap the binary underneath it and points you at `relish upgrade start` instead, where the markers and automatic revert live.

The questions follow the pattern this whole chapter has been preaching: I/O at the edge, logic pure. `run` reads stdin and prints. Everything it decides is a pure function. `decide_install` compares versions and returns an enum (`NotInstalled`, `UpToDate`, `Upgradable`); `build_node_config` maps a `SetupAnswers` struct onto a full `NodeConfig`; `render_config` emits a minimal TOML file containing only the sections the user actually answered, because a newcomer's first config file should not be a wall of defaults. The test for that pair is one line of intent: parse the rendered file and assert it equals the built config. If the generated file and the node's parser ever disagree, the round-trip test fails before a user ever sees it.

There's no new Rust in any of this, which is rather the point. Struct update syntax (`IngressSection { enabled: true, ..IngressSection::default() }`) carries the whole "mostly defaults, with these overrides" story, and `bool::then_some` turns "the join answer was empty" into an `Option<String>` without an `if`/`else` in sight. By chapter thirteen, the language has stopped being the hard part.

## The manual is in the binary

The next thing a newcomer needs after a working node is somewhere to learn what it can do. Sending them back to the repository defeats the single-binary story, so `relish manual` embeds the reference: chapters live in `docs/manual/*.md`, and `rust-embed` compiles them into the executable the same way Brioche ships its dashboard assets. The example configs embed too — `relish manual examples` writes them into the current directory (skipping files you've edited), so every command the chapters print is runnable as printed.

One markdown parse, two faces. pulldown-cmark turns each chapter into an event stream; a small builder folds those events into styled ratatui `Line`s for the terminal, and the same crate's `push_html` produces the single self-contained page behind `relish manual --web`. There is no second markdown dialect to drift out of sync.

That promise is only as good as the options both sides pass to the parser, so they share one constant, `MARKDOWN_OPTIONS`, which turns on tables. The first version passed `Options::empty()` to each, and the manual's reference tables came out as raw pipes in the terminal and a single run-on paragraph in the browser. A `const` of type `pulldown_cmark::Options` works because the crate's flag type can be built at compile time; a Rust `const` is inlined wherever it's used, like a C `#define` that the compiler type-checks. In the terminal, the builder collects each row's cells as vectors of spans, then pads every column to its widest cell once the table ends. It has to wait for the end: the last row might hold the widest cell.

The terminal face is a new, deliberately generic reader: a list pane, a content pane, and fuzzy search, over nothing more than "documents with titles and lines". It follows the reducer discipline from earlier in this chapter — `ReaderState::handle_key` is a pure function the tests drive with synthetic key events; the async loop just owns the terminal and the tick.

Search here is fuzzy (the `nucleo` matcher, the engine behind the Helix editor's pickers), which looks like a contradiction: a few pages ago we declined a fuzzy-matching crate for the cluster search. Both decisions stand. Cluster search matches short, known names — apps called `web`, nodes called `node-03` — where substring matching is predictable and honest. The manual searches prose and file paths, where "clstr" should still find the cluster chapter. Same tool question, different data, different answer.

## Shipping the source

Once documents-in-the-binary machinery exists, a stranger idea becomes a small diff: `relish source` embeds the entire `src/` tree the binary was compiled from. Run it on any machine and you can browse and fuzzy-search the orchestrator's own implementation — `relish source ebpf` opens the reader with the query already typed. It's the logical end of the batteries-included argument: the code is a battery too.

The whole feature is one new module because the reader from the previous section doesn't care what it's showing. Each file becomes a document whose first line is its styled path, so one fuzzy query matches paths and contents alike. No new key bindings, no new search code, no markdown involved.

The cost is binary size, and rust-embed's `compression` feature softened it by compressing each embedded file in release builds (source code deflates well): 3.9 MB for `src/`.

That version had a hole, though: `src/` alone can't be built. No `Cargo.toml`, no `Cargo.lock`, no `build.rs`, none of the eBPF programs or the files the code pulls in with `include_str!`. In 0.2.7 `relish source` moved onto a single zstd tarball of the build, test and read set, only 0.8 MB bigger than the per-file embed despite carrying 60% more, and which CI proves can rebuild every binary. [Chapter 19](19-built-for-agents.md#carrying-the-source) tells that story.

## The command list writes itself

The manual explains how to use relish, but people landing on the repository want something shorter first: what can this thing do? The README answered that with nothing, and `docs/README.md` answered it with a hand-kept table of nearly a hundred rows that had already started to disagree with `--help`. A third copy in the README would have made three places to forget.

We already had one list that can't be wrong, because it *is* the parser. Chapter 1 showed how clap's derive turns the `Command` enum and its `///` comments into argument parsing and help text. The same derive also implements clap's `CommandFactory` trait for `Cli`, which adds an associated function (Rust's name for a function attached to a type rather than to a value, like a static method in Java or a `@classmethod` in Python): `Cli::command()` returns the whole command tree as data. `src/relish/command_reference.rs` walks it with `get_subcommands()`, `get_positionals()` and `get_about()`, skips anything marked `hide = true`, and writes a Markdown list: one line per command, its required flags and positional arguments, and the first line of its doc comment.

The one thing clap doesn't know is how a human would group the commands. That lives in a small `GROUPS` table next to the renderer, each group linking to the manual chapter that goes deeper. `render` returns a `Result`, and forgetting to place a new command in a group is an error that names the command, not a silent omission.

Keeping the list honest is a test in the relish binary. It renders the tree, splices it between the `<!-- relish-commands:start -->` and `<!-- relish-commands:end -->` markers, and fails if the file would change, telling you to run `make reference-commands`. That target runs the same test with `RELIABURGER_UPDATE_REFERENCE` set, and the test writes the file instead of comparing it: the approach `insta` takes with `INSTA_UPDATE`, without a hidden subcommand shipping in every binary. The test carries `#[cfg(feature = "kubernetes")]`, conditional compilation that removes it from builds without the default feature, because `import` and `export` only exist there and the list describes the default build.

The list started life folded inside a `<details>` element in the README. By 0.2.7 it ran to two hundred lines, and the README around it had grown a feature essay, a comparison table and a limits list besides, so a visitor had to scroll past all of it to learn what the project was. We trimmed the README to the website's hero, the five-minute tour, one line per feature and a page of links, and moved the list to the end of the manual's reference chapter, `docs/manual/13_reference.md`. Nothing about the generator changed except where it writes: `REFERENCE_CHAPTER` names the file, the group links became relative to `docs/manual`, and each group became a `###` heading rather than bold text, because `relish manual` renders Markdown in a terminal and can't fold HTML. The note telling contributors to run `make reference-commands` went into an HTML comment, which GitHub and `relish manual` both leave out. The list now also ships inside the binary, so `relish manual reference` and `relish agent manual search` find it offline.

We considered a hand-written section plus a test that every command appears in it. That catches a missing command, but not a stale description or a changed argument, and it still leaves someone typing the list. Generating it cost about as much code as checking it.

## What we learned

The TUI is mostly a lesson in boundaries. One task owns mutable state. Renderers borrow it. Providers own I/O. Effects cross the line between the two. Once those boundaries were explicit, keyboard tests, HTTP tests and screen tests stopped needing special cases.

The event store is intentionally temporary. A later phase can persist events through Ketchup if operators need history across restarts. Full resolved configuration is also absent because the API doesn't expose it, and exec streaming remains request/response despite the design document's broader WebSocket sketch.

For now, Relish gives you apps, instances, nodes, jobs, routes, events, metrics and live logs in one terminal. No collection of half-forgotten watch commands required. Progress.

### Don't show yesterday's stream in today's view

Cancelling a log subscription doesn't remove messages already queued for the
UI. A late message from `team-a/web` could therefore appear after switching to
`team-b/web`. Clearing the buffer alone wasn't enough.

Each subscription now has a generation number. The forwarding task tags every
line and connection-status update with that generation, and the reducer accepts
only the current one. Opening or closing a stream advances the generation and
clears its buffered lines, scroll position and connection error. A regression
test delivers both a late line and a late disconnection after switching streams.
Neither affects the new view.

Log views also calculate their row budget from the terminal's current height.
A fixed thirty-two-line tail hid the newest messages on a short terminal and
wasted space on a tall one. Each entry occupies one row, with long lines clipped
horizontally, so wrapping can't push the tail below the viewport. Home clamps to
the oldest available page instead of skipping beyond the buffer. Tests render
both log views at short and tall sizes and check the newest and oldest entries.

### Keep the node attached to every replica

The terminal used to list only the connected node's instances, so an app whose
only replica ran elsewhere simply vanished. It now asks for cluster status and
keeps each instance's node beside it:

```rust
pub struct ClusterInstanceStatus {
    /// Node name, or `local` for a standalone agent.
    pub node: String,
    /// Node-local workload evidence.
    #[serde(flatten)]
    pub instance: InstanceStatus,
}
```

`#[serde(flatten)]` keeps the JSON flat (the instance's fields sit next to
`node`) while the Rust type stays nested, so renderers can borrow
`&status.instance` and reuse their existing code. If the cluster answer is
incomplete, the UI keeps its last good data and shows the error rather than a
shorter list. Logs and deployment history still said plainly that they covered
the connected node only; one cluster-wide view doesn't make the others
cluster-wide.

### Which image is it running?

For months the app detail's Overview tab ended with `image          unknown`,
for every app. It wasn't a bug in the lookup. There was no lookup: the line
was a string literal, because `InstanceStatus` had no image to show. The node
knew, of course. It pulled the image and started the instance from it, and
`WorkloadInstance` keeps the reference (bound to its digest when apply pinned
one, as in `nginx:1.27@sha256:…`). It just never said.

So `InstanceStatus` grew one more field:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub image: Option<String>,
```

A process workload has no image, so it's `None` there rather than an empty
string. The two serde attributes matter more than usual. `InstanceStatus`
doesn't only travel from Bun to `relish`: for cluster status a node fans out
to its peers' `/v1/status` and parses their answers into the same type. A
0.3.0 node asking a 0.3.1 peer gets a field it doesn't know, and serde skips
unknown fields unless a type says `#[serde(deny_unknown_fields)]`, which this
one doesn't. A 0.3.1 node asking an older peer finds no `image` key, and
`default` makes that `None`. Neither side refuses the other, so the change
needs no bump of the cluster's protocol version.

The Overview shows the distinct images across the app's instances. That's
usually one. Mid-rollout it's two, and the tab lists both rather than picking
the first and hiding the rollout. The Instances tab gets an IMAGE column, so
you can see which replica runs which. With no image from any instance (a
process app, or every node older than the field), it still says `unknown`,
which is now true.

### One table, two screens

The nodes view had the same problem in a different shape. `relish nodes`
grew VERSION, CPU, MEM, DISK and ALLOCATED columns months ago, built from
three answers: gossip's member list, each node's own summary through the
relay, and the leader's allocations. The TUI's nodes view still showed what
the first version of `relish nodes` did: gossip's word and the labels.

Copying the columns would have fixed it until the next one. Instead the TUI
asks `nodes_cmd::fetch_rows` for the very `NodeRow`s the command prints, and
both turn a row into cells with `nodes_cmd::row_cells`, which returns
`[String; 10]`, an array whose length is part of its type. A new column means
changing that `10`, and the compiler then points at every place that lays
the cells out. The two screens differ only in layout. The command pads to
fixed widths, which suits a pipe into `grep`. The TUI sizes each column to
its widest cell, so the table fits a 120-column terminal, and leaves the
SWIM incarnation number to the node's own page.

Sharing the fetch turned up a compile error worth knowing about. The TUI's
data provider promises futures that are `Send`, and `ask_each_node` built its
per-node requests as a lazy `filter(...).map(...)` over borrowed nodes. The
compiler couldn't prove that iterator `Send` "for any two lifetimes", a
known limit of how Rust checks closures inside `async fn`s. Collecting the
requests into a `Vec` before streaming them fixed it, as it had for the
status snapshot reader. Nothing changed at runtime: the requests were
always going to be built.

### Every view, not just one

Saying so plainly was better than lying, but it was still a gap. Deploy
history, recent events and the jobs list all lived in per-node memory: each
agent records its own rollout of the replicas placed on it, its own events and
its own jobs. Ask node 1 about an app whose replicas ran on nodes 2 and 3 and
the Deploys tab said "no deploy history". The dashboard's node page was worse.
Click node 2 and you got node 2's name above node 1's CPU chart, because the
chart read the metrics store of whichever node served the page.

Live logs got their fix in Chapter 6. The other three views all needed the
same shape of answer, so they share one function:

```rust
async fn fan_out_to_peers<T: serde::de::DeserializeOwned>(
    state: &ApiState,
    path: &str,
    timeout: std::time::Duration,
) -> (Vec<(String, T)>, Vec<String>)
```

`T` is a type parameter, the same idea as a Go generic. The part after the
colon is a *bound*: `T` can be any type serde knows how to build from bytes it
doesn't own (`DeserializeOwned`). That's all the function needs to know, so
history entries, events, jobs, instance statuses and `relish top` rows all go
through it. It returns two things: each member's answer beside its name, and
one sorted line per member that failed or timed out. The caller decides what a
partial answer means. For cluster status a missing node is an error, because a
shorter list of replicas looks like a scheduling bug. For history, events and
jobs it's a warning beside the rows we did get.

Each peer is asked with `local=true`. Without it a peer would helpfully fan
out again and every row would come back three times. Peers answer with the
node's service token, which sees every namespace, so the node that merged the
rows trims them to the caller's token scope afterwards. A tenant scoped to
`team-a` sees `team-a`'s jobs from every node, and nothing else.

Every merged row needs its node, so we generalised the wrapper from earlier:

```rust
pub struct NodeTagged<T> {
    pub node: String,
    #[serde(flatten)]
    pub row: T,
}
```

`NodeTagged<DeployHistoryEntry>` and `NodeTagged<JobStatus>` are two
different concrete types the compiler stamps out from one definition. There's
no boxing and no runtime type check, unlike an `interface{}` field in Go. With
`flatten` the JSON stays flat, so a script that read `image` or `state` before
still finds it there, now next to `node`. Events already had a `node` field;
the merge fills it in where the recording node left it empty.

That `node` is the node an event is *about*, and for a while the merge sorted
by it too: `(timestamp, node, sequence)`. It read naturally and was wrong. A
timestamp is whole seconds, and a sequence number counts one process's
events, so within a second only the sequence says which came first, and only
between events the same node recorded. The leader records most of the
cluster's cross-node stories, and #3169's drain test caught it: in one second
the leader recorded a move's `completed` (about the target, `j2`) and then the
drain's `drained` (about the drained node, `j1`), and the timeline showed
`drained` first, because `j1` sorts before `j2` (#3170). So each event now
also carries a `recorder`, the node whose answer held it. A node's own store
leaves it empty, the merge sets it, and the sort is `(timestamp, recorder,
sequence)`. Rust compares tuples field by field, left to right, the way
Python does, so moving one field is the whole change to the ordering.
`one_nodes_events_in_one_second_keep_the_order_it_recorded_them` is the
issue's reproducer. Two recorders' events in the same second still have no
knowable order: a millisecond timestamp would narrow that, but it's a change
to every event and audit record for a guess between two clocks that disagree
by more than a millisecond anyway, so the merge lists them recorder by
recorder and leaves it there.

One compile error from this work is worth showing. The events handler built
the peer's query string with `url::form_urlencoded::Serializer`, right there
in the `async fn`, and axum refused the handler with a wall of trait errors.
The serializer holds a reference to an encoding callback that isn't `Send`, so
it can't move between threads. A value that lives across an `.await` becomes
part of the future, and axum needs futures it can hand to any worker thread.
Moving the query-string building into a plain `fn` fixed it: the serializer
now lives and dies before the first `.await`. In Go you'd find that kind of
problem with the race detector, if you were lucky. Here the compiler found it
before the code ran once.

The views changed in small ways. The Jobs and Events tables grew a NODE
column, the Deploys tab lists one row per node that rolled each deploy out,
and any missing member shows as a yellow `incomplete: node node-3 timed out`
line above the rows. The dashboard's node page asks that node for its status
directly, says "node-3 did not answer" when it can't, and only draws CPU and
memory charts on a node's own page. The tests live in
`src/bun/api/cluster_view_tests.rs`: each view gets a fake peer on an
ephemeral port, and the tests check the merge, the warning for a member that
doesn't answer, that a `local=true` request never fans out, and that a scoped
token's rows stay inside its namespace.

The live event stream was the last view to stay local. `/v1/ws/events` sent the
connected node's events, so the TUI's events view caught other nodes' only on
its two-second refresh of the merged list. Now the stream opens with the
cluster's recent events, merged as `/v1/events` merges them, and then relays
every member's new ones. Each node offers its own new events as SSE on
`/v1/events?follow=true&local=true`, and the node you're connected to follows
each member's feed the way a cluster-wide `relish logs -f` follows each node's
log stream: it re-reads the membership every two seconds, opens feeds to new
members, drops those of members that left, and reopens one that ended. Its own
feed subscribes before it reads the backlog, so an event recorded in between
arrives twice; the live half drops it by recorder, sequence and timestamp
(the recorder, not the node the event is about, owns the sequence). The
timestamp is there because sequences are per process: a member that restarts
counts from one again, and without it its first new events would look like
ones the backlog already sent. `the_live_event_stream_merges_every_members_events`
checks both halves against a fake peer.

The manual, meanwhile, told operators three times to run `relish events`, a
command that didn't exist: the merged listing had an API and a client method,
and only the TUI called them. The 0.2.2 CLI review (D36) added the command.
It's thin on purpose. `EventsFilter` turns `--app`, `--severity` and
`--limit` into the `/v1/events` query, the node does the filtering and the
fan-out, and `EventsReport` renders the answer as a table with the same
`TIME (UTC)` and target columns as `relish audit`, through the same `target`
function. A `#[serde(transparent)]`
newtype is how one value gets two faces: `Serialize` passes straight through to
the API's `ClusterEvents`, so `-o json` prints exactly what the API sent,
while `Display` belongs to the wrapper and draws the table.

The NODE column exposed one thing the views hadn't been ready for. Pressing
Enter on a job opened `View::JobDetail { name, namespace }`, and the page
showed the first job with that name. Before the merge there was only ever one;
now node 2's failed run and node 1's finished one share a name, and choosing
node 2's row showed node 1's. The view now carries the node and instance too,
the same identity the row has, and the page looks up exactly that. When a view
is keyed by less than the row it was opened from, it will eventually show the
wrong row. `job_detail_shows_the_selected_nodes_instance` pins it.

### Finding the line that matters

Picture the Wyse lab: three nodes, an app that keeps restarting, and two
hundred log lines a minute scrolling past. You want the one that says
`error`. The logs view could already filter on `/`, but it didn't show where
in each line the match was, and the app detail's Logs and Metrics tabs had no
search at all. The Metrics tab didn't even show every metric: it picked the
rows whose names contained `cpu` or `memory` and drew two sparklines.

Now `/` opens a search box in all three places. Only the lines containing the
text stay, ignoring case, each match is red and bold, and a line above them
says `filter: error (2 of 40 lines)`. Esc clears it. The Metrics tab lists
every series the app exports, one row each, as Prometheus writes them
(`http_requests_total{route="/health"}`), with its last value and a sparkline,
and the search covers labels as well as names.

The highlight is the interesting part, because it needs to know *where* the
match is, in bytes, so it can cut the line into three spans: before, match,
after. The obvious way is to lowercase both strings and call `find`. It's
also wrong, and Rust is the language that makes you notice. A Rust `String`
is UTF-8, and `"İ".to_lowercase()` is two characters, `i` and a combining
dot, three bytes where the original had two. An offset found in the
lowercased copy can land in the middle of a character in the original, and
slicing a `&str` there (`&text[3..7]`) panics rather than hand you half a
character. C would hand you the half character; Python and Go would both let
the offsets quietly drift.

So `matching.rs` compares a character at a time against the line as it is:

```rust
fn match_length(text: &str, needle: &[char]) -> Option<usize> {
    let mut characters = text.char_indices();
    for wanted in needle {
        let (_, found) = characters.next()?;
        if !found.to_lowercase().eq(wanted.to_lowercase()) {
            return None;
        }
    }
    Some(characters.next().map_or(text.len(), |(index, _)| index))
}
```

`char_indices` yields each character with its byte offset, so the answer is
always a character boundary. `char::to_lowercase` returns an iterator, not a
`char`, precisely because one character can lowercase to several, and
`Iterator::eq` compares two iterators item by item. `match_ranges` walks the
line calling this and returns a `Vec<Range<usize>>`: `Range` is the type
behind `3..7`, a start and an end you can slice with. The same function
decides which lines are shown, so the count, the filtering and the highlight
can't disagree.

The colour is `Color::Red` with `Modifier::BOLD`, not one of the theme's RGB
values. The appliance's console (#2150) has sixteen colours, and an RGB
highlight there comes out as whatever the nearest one happens to be.

Two things only showed up once the search worked. The filter is one field on
`TuiApp`, shared by every screen, so a search for `error` in the logs came
back as a filter on the apps list when you pressed Esc. Now pushing a view,
popping one or switching tabs clears it. And Esc used to mean "back", so
clearing a search would have closed the view you searched in. Esc clears a
search first; the next Esc goes back.

`render_to_string` drops styles, as "Testing a screen" explained, so the
snapshots show which lines survive a search (some, none, a match mid-line)
but not the red. One test renders into a `TestBackend` and reads the cells
under `health` back: red and bold on the match, not on `GET /` before it or
` 200` after. The span splitting has its own unit tests, with several
matches in one line and a match at either end.

### Killing from the Instances tab

The Instances tab was a read-only table. In the Wyse lab the next thing
anyone wanted, having found the replica that misbehaved, was to kill it and
watch the scheduler bring up another. That meant leaving the TUI for
`relish fault kill web --instance web-1 --node node-2 --acknowledge`.

Now ↑ and ↓ select a row and `k` (or Ctrl-K) asks:

```text
Kill instance web-1 on node-2? The scheduler starts a replacement. [y/N]
```

Only `y` kills. Enter, `n`, Esc, even `q`, cancel it, which is why the
capital `N` is the default. A key that destroys something should need a
deliberate second key, and the test `k_without_confirming_does_nothing`
presses each of those after `k` and checks nothing was queued.

The interesting decision is what the kill *is*. We could have added a
"restart instance" endpoint to Bun. We didn't, because Smoker already has
one, with everything a kill should have: the fault is recorded, so it shows
in `relish fault list` and the events; the API audits it under the caller's
token; and Smoker's safety rails apply, so a namespace-scoped token can't
reach another tenant's replica. A second path would have needed all of that
again, and would have drifted. So `fault.rs` gained one function,
`instance_kill_request`, which builds the request the command builds from
`--namespace`, `--instance`, `--node`, `--acknowledge` and `--reason`, and
the TUI sends it through the same `BunClient::inject_fault`. A test
serialises both requests to JSON and compares them, so they can't drift
apart quietly. Its reason is `relish tui`, so the audit log says where the
kill came from.

The reducer stays pure. A `y` doesn't send anything; it pushes
`Effect::KillInstance(InstanceTarget)` onto `pending`, and the event loop
spawns the request and posts the answer back as a message. The answer goes
in the status line. Success says which fault id did it and asks for a
refresh; a refusal shows the API's own words (`kill refused: …`), because
"403" tells nobody which rail they hit. A refusal is also not a lost
connection, so it doesn't turn the header red.

The prompt holds the whole `InstanceTarget`, not the cursor position. A
refresh can reorder or shorten the list between `k` and `y`, and a prompt
that names `web-1` must kill `web-1`, not whatever row slid under the
cursor. It's the job-detail lesson again: carry the identity of the row,
not where it was.

### What runs on this node?

The Wyse lab asked the k9s question next. You pick a node because you want
to reboot it, or update its OS, or pull it out of the rack. What runs there,
and what breaks if it goes?

The node page had the answer's raw material and showed none of it. It listed
the node's own numbers (version, CPU, memory, disk, allocation) and nothing
about its workloads. Yet the TUI already polls the cluster status, and every
row of it is a `ClusterInstanceStatus` that names its node. So the page grew
tabs, as the app detail has, and `View::NodeDetail` gained a field:

```rust
NodeDetail {
    node: String,
    tab: NodeTab,
},
```

`NodeTab` has three variants: Overview, Workloads and Maintenance. Adding the
field broke every place that built or matched a `NodeDetail`, which is the
point. The compiler listed them: the nodes list's Enter, the search results,
the renderer and the tab cycling. No view could quietly forget it had tabs
now.

Workloads is the app detail's Instances tab turned on its side. The same
instance list, filtered by node instead of by app, through
`TuiApp::node_instances`. ↑ and ↓ select a row and Enter opens that app's
detail, so "what's this thing on node-2?" is two keys away. There's no `k`
here. The page is for looking before you act, and the kill lives where you
can see the app's other replicas.

Maintenance asks one question: if this node went away, what would we lose?
`impact::node_impact` answers it from data the TUI already holds. For each
app with an instance on the node, it counts the app's ready replicas on the
other nodes that are still up. None left means the app goes down: a
single-replica app, or one whose other replicas are failing anyway. One left
means it keeps serving with no spare. More than one, and it barely notices.
The table puts the worst first:

```text
council   a voter: the council loses quorum, only 1 of 3 voters would answer
APP     NAMESPACE  HERE  READY ELSEWHERE  IMPACT            DATA
cache   default       1                0  goes down         here
app-2   default       1                1  loses redundancy  -
web     default       1                2  keeps serving     -
```

The council line reuses the upgrade orchestrator's own check,
`live_quorum_headroom_ok`, which asks before a bun upgrade restarts a voter
whether the rest can still commit. The summary already says how many voters
there are and how many answer. One wrinkle: that function waves a lone voter
through, since a one-node council has no other way to upgrade. For the
"what if it's gone" question, losing your only voter loses the council, so
`council_impact` says so before it asks.

The DATA column needed one thing the TUI didn't have. An OS rollout leaves an
app on its node when it keeps data there, in a managed volume or a host-path
mount (#2120), and the scheduler agrees. That's the replica you can't just
move. Only the leader's desired state and the node itself know an app's
volumes, so `InstanceStatus` grew one more optional field:

```rust
#[serde(default, skip_serializing_if = "std::ops::Not::not")]
pub data_on_node: bool,
```

The node fills it with `stays_through_os_rollout`, the very function the
rollout uses, so the page and the rollout can't disagree about which apps
stay. `skip_serializing_if` takes a path to a function that gets
`&bool` and returns `bool`. `std::ops::Not::not` is the trait method behind
the `!` operator, so the field is left out whenever it's `false` and the
JSON of an app with no volumes doesn't change. As with `image`, `default`
reads a missing key as `false`, so an older node's answer still parses.

It's a forecast from the last refresh, not a promise. The scheduler decides
where replacements go, and a replica that's starting now may be ready by the
time you pull the plug. Still, a red `goes down` line before a reboot beats
finding out from the pager after it.


### The same pattern on a monitor

The appliance's console on tty1 (#2150) is a second ratatui program built the same way: messages, one reducer, views that only read the state, `TestBackend` snapshots. It doesn't reuse this chapter's views. It has six tabs of its own and a hidden seventh, a game whose kill mode chapter 8 describes. It's read-only unless the cluster turns that mode on, and draws for the Linux console's 16 colours and kernel font. Chapter 15a, "A screen with no login", walks through it.
