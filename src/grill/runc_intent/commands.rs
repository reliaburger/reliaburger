//! Short runtime mutations admitted under an exclusive generation claim.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::grill::command::{
    CommandId, CommandOutput, CommandState, OwnedCommands, ask_while_late,
};

use super::{IntentClaim, IntentPhase, RuntimeIntent};

/// Long-lived command whose identity must precede activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRole {
    /// Foreground Runc launcher and its container descendants.
    Launcher,
    /// Rootless network helper for this container.
    RootlessNetwork,
}

impl RuntimeRole {
    const ALL: [Self; 2] = [Self::Launcher, Self::RootlessNetwork];
}

/// How long admission waits for an earlier short command, or an earlier
/// network helper, to retire.
///
/// The independent owner retires a command once it exits, whoever started
/// it. A caller that went away (a dropped state read, or a Bun that exec'd
/// into an upgrade) can leave one still finishing when the next caller is
/// admitted, and refusing at once made a freshly exec'd Bun fail adoption
/// and exit (#734, #778). A command still running after this long is treated
/// as stuck, and admission refuses as before.
const EARLIER_COMMAND_RETIREMENT: Duration = Duration::from_secs(5);

/// Command admission and retirement for one exclusively claimed OCI generation.
///
/// Each operation retains the claim until its worker finishes, even when its
/// caller cancels. Errors leave durable intent and command ownership for retry.
/// A recovered collection must seal and drain commands before resource cleanup.
#[derive(Debug)]
pub struct IntentCommands {
    claim: IntentClaim,
    commands: OwnedCommands,
    launcher: OwnedCommands,
    rootless_network: OwnedCommands,
    drained: bool,
}

/// A captured owner capability; it cannot register independent role commands.
pub(crate) struct RoleExecution {
    commands: OwnedCommands,
    id: CommandId,
}

impl RoleExecution {
    /// Wait through the captured owner; caller cancellation closes its exec socket.
    pub(crate) async fn execute(&self, command: &[String]) -> io::Result<crate::grill::ExecOutput> {
        self.commands
            .exec(&self.id, command)
            .await
            .map_err(io::Error::other)
    }
}

impl RoleExecution {
    /// Start a streaming exec through the captured owner (#710). The
    /// returned session holds the owner socket; dropping it kills the
    /// command.
    pub(crate) async fn attach(
        &self,
        command: &[String],
        request: &crate::grill::exec_stream::AttachRequest,
    ) -> io::Result<crate::grill::exec_stream::ExecSession> {
        self.commands
            .attach(&self.id, command, request)
            .await
            .map_err(io::Error::other)
    }
}

impl IntentClaim {
    /// Attach short runtime mutations to this exact published generation.
    /// The Bun executable provides the independent foreground command owner.
    pub fn supervise_commands(self, executable: PathBuf) -> io::Result<IntentCommands> {
        let record = self
            .record
            .as_ref()
            .ok_or_else(|| io::Error::other("runtime commands require published intent"))?;
        let directory = self
            .journal
            .directory
            .join("records")
            .join(&self.instance.0)
            .join("generations")
            .join(&record.generation.0);
        Ok(IntentCommands {
            claim: self,
            commands: OwnedCommands::new(directory.join("mutations"), executable.clone()),
            launcher: OwnedCommands::new(directory.join("launcher"), executable.clone()),
            rootless_network: OwnedCommands::new(directory.join("rootless-network"), executable),
            drained: false,
        })
    }

    async fn bind_role(mut self, role: RuntimeRole, id: CommandId) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent to bind"))?;
            if record.phase != IntentPhase::Owned {
                return Err(io::Error::other("runtime role admission is sealed"));
            }
            match role {
                RuntimeRole::Launcher => {
                    if record.roles.launcher.is_some() {
                        return Err(io::Error::other("runtime launcher is already bound"));
                    }
                    record.roles.launcher = Some(id);
                }
                RuntimeRole::RootlessNetwork => {
                    if let Some(previous) = record.roles.rootless_network.replace(id) {
                        record.roles.retired_rootless_network.push(previous);
                    }
                }
            }
            super::persist(
                &self
                    .journal
                    .directory
                    .join("records")
                    .join(&self.instance.0),
                record,
            )?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn begin_retirement(mut self) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let record = self
                .record
                .as_mut()
                .ok_or_else(|| io::Error::other("no runtime intent to seal"))?;
            if !matches!(record.phase, IntentPhase::Retired { .. }) {
                record.phase = IntentPhase::Retiring;
                super::persist(
                    &self
                        .journal
                        .directory
                        .join("records")
                        .join(&self.instance.0),
                    record,
                )?;
            }
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl IntentCommands {
    /// Original request and retirement phase protected by this collection.
    pub fn record(&self) -> Option<&RuntimeIntent> {
        self.claim.record()
    }

    fn collection(&self, role: RuntimeRole) -> &OwnedCommands {
        match role {
            RuntimeRole::Launcher => &self.launcher,
            RuntimeRole::RootlessNetwork => &self.rootless_network,
        }
    }

    fn binding(&self, role: RuntimeRole) -> Option<&CommandId> {
        let record = self.record()?;
        match role {
            RuntimeRole::Launcher => record.roles.launcher.as_ref(),
            RuntimeRole::RootlessNetwork => record.roles.rootless_network.as_ref(),
        }
    }

    /// Check every role's binding against its owner before signalling any
    /// command. An unbound prepared attempt is a crash before activation
    /// permission; executed ones are corruption. Asks each bound role's
    /// owner for its state, so a busy owner can answer late. Idempotent,
    /// not read-only: observing an owner that died after its workload ended
    /// completes that retirement record, and asking again finds it done.
    pub(crate) async fn validate_roles(&self) -> io::Result<()> {
        let record = self
            .record()
            .ok_or_else(|| io::Error::other("no runtime role intent"))?;
        for role in RuntimeRole::ALL {
            let collection = self.collection(role);
            let ids = collection.inventory().await.map_err(io::Error::other)?;
            let mut bindings: HashSet<&CommandId> = self.binding(role).into_iter().collect();
            let previous = match role {
                RuntimeRole::Launcher => &[][..],
                RuntimeRole::RootlessNetwork => record.roles.retired_rootless_network.as_slice(),
            };
            if !previous.is_empty() && self.binding(role).is_none() {
                return Err(io::Error::other(
                    "retired helpers have no current role binding",
                ));
            }
            for previous in previous {
                if !bindings.insert(previous) {
                    return Err(io::Error::other("duplicate runtime helper binding"));
                }
            }
            let observed: HashSet<&CommandId> = ids.iter().collect();
            if !bindings.is_subset(&observed) {
                return Err(io::Error::other(
                    "runtime role binding does not match command inventory",
                ));
            }
            for id in ids {
                let state = collection.state(&id).await.map_err(io::Error::other)?;
                if !bindings.contains(&id) {
                    if !matches!(state, CommandState::Prepared | CommandState::Cancelled) {
                        return Err(io::Error::other("unbound runtime role has executed"));
                    }
                } else if Some(&id) != self.binding(role)
                    && !matches!(
                        state,
                        CommandState::Cancelled | CommandState::Retired { .. }
                    )
                {
                    return Err(io::Error::other("earlier network helper has not retired"));
                }
            }
        }
        Ok(())
    }

    async fn prepare_role_admission(&self, role: RuntimeRole) -> io::Result<()> {
        let collection = self.collection(role);
        let ids = collection.inventory().await.map_err(io::Error::other)?;
        if role == RuntimeRole::Launcher {
            if self.binding(role).is_some() || !ids.is_empty() {
                return Err(io::Error::other("runtime launcher already owns an attempt"));
            }
            return Ok(());
        }
        // An earlier helper can still be exiting when its replacement is
        // admitted: its owner reports it running until it reaps it, and a Bun
        // that exec'd mid-replacement adopts at once (#778). Give it the same
        // bounded wait as an earlier short command; one still running after
        // that is a live owner, and replacing it would run two helpers.
        let deadline = tokio::time::Instant::now() + EARLIER_COMMAND_RETIREMENT;
        for id in ids {
            loop {
                match collection.state(&id).await.map_err(io::Error::other)? {
                    CommandState::Prepared => {
                        collection
                            .retire(&id, Duration::from_secs(15))
                            .await
                            .map_err(io::Error::other)?;
                        break;
                    }
                    CommandState::Cancelled | CommandState::Retired { .. } => break,
                    CommandState::Running { .. } if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    CommandState::Running { pid } => {
                        return Err(io::Error::other(format!(
                            "runtime network helper {} is still running (pid {pid})",
                            id.as_str()
                        )));
                    }
                }
            }
        }
        // A pending owner's activation could race cancellation. Its positive
        // terminal record, not the earlier Prepared snapshot, permits replacement.
        self.validate_roles().await?;
        for id in collection.inventory().await.map_err(io::Error::other)? {
            if !matches!(
                collection.state(&id).await.map_err(io::Error::other)?,
                CommandState::Cancelled | CommandState::Retired { .. }
            ) {
                return Err(io::Error::other("runtime network helper has not retired"));
            }
        }
        Ok(())
    }

    /// Bind a long-lived command durably before asking its owner to activate it.
    /// Cancellation retains the claim through binding and activation acknowledgement.
    /// Only a network helper may replace an earlier positively retired role;
    /// the workload launcher is never implicitly repeated.
    pub async fn start_role(
        self,
        role: RuntimeRole,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
    ) -> io::Result<Self> {
        self.start_role_leased(role, program, arguments, environment, None)
            .await
    }

    /// Bind a long-lived command durably before asking its owner to activate it.
    /// Cancellation retains the claim through binding and activation acknowledgement.
    /// Only a network helper may replace an earlier positively retired role;
    /// the workload launcher is never implicitly repeated. A launcher for a
    /// workload under a writer lease (#2114) starts with `writer_lease`, and
    /// is refused without one.
    pub async fn start_role_leased(
        mut self,
        role: RuntimeRole,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        writer_lease: Option<crate::moves::writer_lease::LeasedStart>,
    ) -> io::Result<Self> {
        let program = program.to_owned();
        let arguments = arguments.to_vec();
        let environment = environment.clone();
        tokio::spawn(async move {
            if !self
                .record()
                .is_some_and(|record| record.phase == IntentPhase::Owned)
            {
                return Err(io::Error::other("runtime role admission is sealed"));
            }
            self.validate_roles().await?;
            self.await_terminal_commands().await?;
            if self
                .record()
                .ok_or_else(|| io::Error::other("missing runtime intent"))?
                .from_previous_boot()
                .await?
            {
                return Err(io::Error::other(
                    "runtime role belongs to a previous kernel boot",
                ));
            }
            // The launcher of a workload under a writer lease (#2114) runs
            // under it too, and its owner's record says so: without a lease,
            // this refuses, and so would the owner.
            let leased = role == RuntimeRole::Launcher
                && self.record().is_some_and(|record| record.spec.writer_lease);
            if leased && writer_lease.is_none() {
                return Err(io::Error::other(
                    "this workload runs under a writer lease, and none was granted",
                ));
            }
            self.prepare_role_admission(role).await?;
            let id = self
                .collection(role)
                .prepare_leased(&program, &arguments, &environment, leased)
                .await
                .map_err(io::Error::other)?;
            self.claim = self.claim.bind_role(role, id.clone()).await?;
            self.collection(role)
                .start_leased(&id, writer_lease)
                .await
                .map_err(io::Error::other)?;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Recover positive state from the exact role binding, never an adopted PID.
    /// None means no command was authorised for this role, including prepared attempts.
    /// Extend the writer lease of `role`'s bound command to `lease`, or end
    /// it now when `None` (#2114). Returns the expiry its owner holds, or
    /// `None` when no command of the role runs (#3352): none is bound yet,
    /// or the bound one hasn't started or has retired. A start takes its
    /// lease from Bun's book, so a push that comes before it loses nothing.
    pub async fn role_writer_lease(
        &self,
        role: RuntimeRole,
        lease: Option<crate::moves::writer_lease::WriterLease>,
    ) -> io::Result<Option<u64>> {
        let Some(id) = self.binding(role) else {
            return Ok(None);
        };
        let commands = self.collection(role);
        let pushed = match lease {
            Some(lease) => commands.renew_writer_lease(id, lease).await,
            None => commands.revoke_writer_lease(id).await.map(|()| 0),
        };
        let error = match pushed {
            Ok(expiry) => return Ok(Some(expiry)),
            Err(error) => error,
        };
        // Only a failed push asks the owner what state its command is in,
        // so the usual renewal costs one request.
        match commands.state(id).await {
            Ok(CommandState::Prepared | CommandState::Cancelled | CommandState::Retired { .. }) => {
                Ok(None)
            }
            Ok(CommandState::Running { .. }) | Err(_) => Err(io::Error::other(error)),
        }
    }

    pub async fn role_state(&self, role: RuntimeRole) -> io::Result<Option<CommandState>> {
        self.validate_roles().await?;
        match self.binding(role) {
            Some(id) => Ok(Some(
                self.collection(role)
                    .state(id)
                    .await
                    .map_err(io::Error::other)?,
            )),
            None => Ok(None),
        }
    }

    /// Observe the bound network helper, first settling one an earlier process
    /// bound but never started. A Bun that exec'd between binding a replacement
    /// helper and starting it leaves that helper Prepared, and nothing would
    /// ever start it (#778). Under this exclusive claim it is cancelled, so the
    /// caller can replace it. One whose owner is starting right now gets up to
    /// [`EARLIER_COMMAND_RETIREMENT`] to leave Prepared before this refuses.
    pub async fn settle_network_helper(&self) -> io::Result<Option<CommandState>> {
        let role = RuntimeRole::RootlessNetwork;
        let deadline = tokio::time::Instant::now() + EARLIER_COMMAND_RETIREMENT;
        loop {
            let state = self.role_state(role).await?;
            if state != Some(CommandState::Prepared) {
                return Ok(state);
            }
            let id = self
                .binding(role)
                .ok_or_else(|| io::Error::other("runtime network helper is unbound"))?;
            // As in await_terminal_commands: cancel_unstarted takes the owner
            // lock first, so a bootstrapper still on its way runs nothing, and
            // an owner that holds the lock is left to start.
            if self
                .collection(role)
                .cancel_unstarted(id)
                .await
                .map_err(io::Error::other)?
            {
                crate::diag!(
                    "bun: cancelled network helper {} for {}: an earlier process bound it but never started it",
                    id.as_str(),
                    self.claim.instance.0
                );
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "runtime network helper {} is still starting",
                    id.as_str()
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Capture the immutable owner capability before releasing the adapter mutex.
    /// The independent owner fences and retires auxiliary work, including requests
    /// queued before sealing but delivered while retirement is in progress.
    pub(crate) async fn execution(&self, role: RuntimeRole) -> io::Result<RoleExecution> {
        if !self
            .record()
            .is_some_and(|record| record.phase == IntentPhase::Owned)
        {
            return Err(io::Error::other("runtime exec admission is sealed"));
        }
        if !matches!(
            self.role_state(role).await?,
            Some(CommandState::Running { .. })
        ) {
            return Err(io::Error::other("runtime role is not running"));
        }
        let id = self
            .binding(role)
            .ok_or_else(|| io::Error::other("runtime role is unbound"))?
            .clone();
        Ok(RoleExecution {
            commands: self.collection(role).clone(),
            id,
        })
    }

    /// Locate the bound role's original logs after validating its complete inventory.
    pub async fn role_log_stem(&self, role: RuntimeRole) -> io::Result<Option<PathBuf>> {
        self.validate_roles().await?;
        self.binding(role)
            .map(|id| self.collection(role).log_stem(id).map_err(io::Error::other))
            .transpose()
    }

    /// Run a short mutation while retaining exclusive generation authority.
    /// Non-zero exit status is returned as output; the runtime interprets it.
    /// A wait timeout retains the command and prevents further normal admission.
    pub async fn run(
        self,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> io::Result<(Self, CommandOutput)> {
        if self
            .record()
            .ok_or_else(|| io::Error::other("missing runtime intent"))?
            .from_previous_boot()
            .await?
        {
            return Err(io::Error::other(
                "runtime command belongs to a previous kernel boot",
            ));
        }
        self.execute(program, arguments, environment, timeout, false)
            .await
    }

    /// Run a command that only reads, such as `runc state` or `nft list`,
    /// without a durable command record (#2628).
    ///
    /// A mutation's record exists so that a crash never leaves one half
    /// done with nobody knowing it ran: recovery retires it before any
    /// cleanup. A read leaves nothing to retire. If Bun dies during one, it
    /// ends on its own and changed nothing, so its record and the 13
    /// flushes that keep it would protect nothing. It is admitted as a
    /// mutation is, though, while this generation is owned or drained for
    /// cleanup, and only once every earlier mutation has retired, so it
    /// never reads ahead of one. Unlike [`run`](Self::run), it borrows the
    /// claim: a failed read leaves nothing for recovery to settle.
    pub async fn query(
        &self,
        program: &Path,
        arguments: &[String],
        timeout: Duration,
    ) -> io::Result<CommandOutput> {
        let record = self
            .record()
            .ok_or_else(|| io::Error::other("missing runtime intent"))?;
        let admitted = match record.phase {
            IntentPhase::Owned => !record.from_previous_boot().await?,
            IntentPhase::Retiring => self.drained,
            IntentPhase::Retired { .. } => false,
        };
        if !admitted {
            return Err(io::Error::other(
                "runtime query admission is sealed or cleanup is undrained",
            ));
        }
        self.validate_roles().await?;
        self.await_terminal_commands().await?;
        crate::grill::command::run_query(program, arguments, timeout)
            .await
            .map_err(io::Error::other)
    }

    /// Run a cleanup mutation only after sealing and draining this generation.
    /// Every earlier cleanup command must also have positively retired.
    pub async fn run_cleanup(
        self,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> io::Result<(Self, CommandOutput)> {
        self.execute(program, arguments, environment, timeout, true)
            .await
    }

    async fn execute(
        self,
        program: &Path,
        arguments: &[String],
        environment: &BTreeMap<String, String>,
        timeout: Duration,
        cleanup: bool,
    ) -> io::Result<(Self, CommandOutput)> {
        let program = program.to_path_buf();
        let arguments = arguments.to_vec();
        let environment = environment.clone();
        // Dropping this JoinHandle detaches the worker. The claim remains in it
        // through publication and execution, including nested blocking workers.
        tokio::spawn(async move {
            let record = self
                .claim
                .record
                .as_ref()
                .ok_or_else(|| io::Error::other("runtime commands require published intent"))?;
            let admitted = if cleanup {
                self.drained && record.phase == IntentPhase::Retiring
            } else {
                record.phase == IntentPhase::Owned
            };
            if !admitted {
                return Err(io::Error::other(
                    "runtime command admission is sealed or cleanup is undrained",
                ));
            }
            self.validate_roles().await?;
            self.await_terminal_commands().await?;
            self.commands
                .prune_retired()
                .await
                .map_err(io::Error::other)?;
            let id = self
                .commands
                .prepare(&program, &arguments, &environment)
                .await
                .map_err(io::Error::other)?;
            self.commands.start(&id).await.map_err(io::Error::other)?;
            let output = self
                .commands
                .wait(&id, timeout)
                .await
                .map_err(io::Error::other)?;
            Ok((self, output))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Persist refusal of new work, then positively retire every admitted mutator.
    /// Caller cancellation retains the claim through this bounded drain.
    /// A failed or timed-out drain leaves the generation sealed for recovery.
    ///
    /// The drain's role checks ask each running role's owner for its state,
    /// one short request each. A late answer is asked again within
    /// `timeout`, so a busy owner delays the drain rather than failing it
    /// (#2328); any other refusal, like an owner that died while its
    /// workload runs, fails it at once. Retiring a command already asks
    /// again on its own.
    pub async fn seal(mut self, timeout: Duration) -> io::Result<Self> {
        tokio::spawn(async move {
            self.claim = self.claim.begin_retirement().await?;
            let mut late = None;
            let drained = tokio::time::timeout(timeout, async {
                ask_while_late(&mut late, || self.validate_roles()).await?;
                for role in RuntimeRole::ALL {
                    let collection = self.collection(role);
                    for id in collection.inventory().await.map_err(io::Error::other)? {
                        collection
                            .retire(&id, timeout)
                            .await
                            .map_err(io::Error::other)?;
                    }
                }
                for id in self.commands.inventory().await.map_err(io::Error::other)? {
                    self.commands
                        .retire(&id, timeout)
                        .await
                        .map_err(io::Error::other)?;
                }
                ask_while_late(&mut late, || async {
                    self.require_terminal_roles().await?;
                    self.require_terminal_commands().await
                })
                .await
            })
            .await;
            drained.map_err(|_| retirement_timed_out(late))??;
            self.drained = true;
            Ok(self)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Persist a discovery hold while retaining exclusive generation authority.
    pub async fn retain_network(mut self, container_index: u16) -> io::Result<Self> {
        self.claim = self.claim.retain_network(container_index).await?;
        Ok(self)
    }

    /// Persist the image's stop signal beside the intent (#1309).
    pub async fn record_image_stop_signal(
        mut self,
        signal: crate::grill::stop::StopSignal,
    ) -> io::Result<Self> {
        self.claim = self.claim.record_image_stop_signal(signal).await?;
        Ok(self)
    }

    /// Persist the original publisher's release before address retirement.
    pub async fn release_network(mut self, reference: super::NetworkReference) -> io::Result<Self> {
        self.claim = self.claim.release_network(reference).await?;
        Ok(self)
    }

    /// Confirm retirement after the runtime has separately verified resource absence.
    /// The command inventory is rechecked while the claim still excludes admissions.
    pub async fn finish(self, exit_code: Option<i32>) -> io::Result<()> {
        tokio::spawn(async move {
            if !self.drained {
                return Err(io::Error::other(
                    "runtime commands must be drained before retirement",
                ));
            }
            self.require_terminal_roles().await?;
            self.require_terminal_commands().await?;
            self.claim.retire(exit_code).await?;
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn require_terminal_roles(&self) -> io::Result<()> {
        self.validate_roles().await?;
        for role in RuntimeRole::ALL {
            let collection = self.collection(role);
            for id in collection.inventory().await.map_err(io::Error::other)? {
                if !matches!(
                    collection.state(&id).await.map_err(io::Error::other)?,
                    CommandState::Cancelled | CommandState::Retired { .. }
                ) {
                    return Err(io::Error::other("runtime role has not retired"));
                }
            }
        }
        Ok(())
    }

    async fn require_terminal_commands(&self) -> io::Result<()> {
        match self.unretired_command().await? {
            None => Ok(()),
            Some(unretired) => Err(earlier_command_running(&unretired)),
        }
    }

    /// Admit new work once every earlier command has retired, waiting up to
    /// [`EARLIER_COMMAND_RETIREMENT`] for one that is still finishing.
    async fn await_terminal_commands(&self) -> io::Result<()> {
        let deadline = tokio::time::Instant::now() + EARLIER_COMMAND_RETIREMENT;
        while let Some(unretired) = self.unretired_command().await? {
            // This claim is exclusive and every caller keeps it from prepare
            // through start, so a Prepared command here has no caller left:
            // its process exec'd or failed before starting the owner. Nothing
            // will ever start it, so waiting can't help (#812). Cancel it,
            // which also fences a bootstrapper still on its way.
            if let (id, CommandState::Prepared) = &unretired
                && self
                    .commands
                    .cancel_unstarted(id)
                    .await
                    .map_err(io::Error::other)?
            {
                crate::diag!(
                    "bun: cancelled runtime command {} for {}: an earlier process prepared it but never started it",
                    id.as_str(),
                    self.claim.instance.0
                );
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(earlier_command_running(&unretired));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// The first recorded short command that is not positively terminal,
    /// with the state it was last seen in.
    async fn unretired_command(&self) -> io::Result<Option<(CommandId, CommandState)>> {
        for id in self.commands.inventory().await.map_err(io::Error::other)? {
            let state = self.commands.state(&id).await.map_err(io::Error::other)?;
            if !matches!(
                state,
                CommandState::Cancelled | CommandState::Retired { .. }
            ) {
                return Ok(Some((id, state)));
            }
        }
        Ok(None)
    }
}

/// A drain that ran out of time, with the owner's last late answer when
/// that is what it was waiting on.
fn retirement_timed_out(late: Option<io::Error>) -> io::Error {
    let message = match late {
        Some(error) => format!(
            "runtime command retirement timed out; the process owner was still answering late: {error}"
        ),
        None => "runtime command retirement timed out".into(),
    };
    io::Error::new(io::ErrorKind::TimedOut, message)
}

/// Name the command that blocks admission and its state, so a refusal in a
/// log says whether it was still running or never started.
fn earlier_command_running((id, state): &(CommandId, CommandState)) -> io::Error {
    io::Error::other(format!(
        "an earlier runtime command has not retired ({} is {state:?})",
        id.as_str()
    ))
}
