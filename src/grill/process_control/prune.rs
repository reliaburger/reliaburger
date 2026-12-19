//! Garbage collection only for command IDs that are never reused.

use super::*;

impl ProcessControl {
    /// Remove positive terminal command evidence under exclusive collection ownership.
    /// Only OwnedCommands may use this: ordinary workload instance IDs are reusable.
    pub(crate) async fn prune_retired_commands(&self) -> io::Result<usize> {
        let launches = self.inventory().await?;
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            match std::fs::symlink_metadata(&this.root) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
                Err(error) => return Err(error),
                Ok(_) => validate_directory(&this.root)?,
            }
            let garbage = this
                .root
                .parent()
                .ok_or_else(|| io::Error::other("command collection has no parent"))?
                .join("retired-commands");
            create_directory(&garbage)?;
            reap_garbage(&garbage)?;
            let mut removed = 0;
            for launch in launches {
                let id = launch.instance_id;
                let observed = this.load(&id)?;
                if !terminal(&observed.phase) {
                    continue;
                }
                let directory = this.directory(&id)?;
                let _operation = operation_lock(&directory)?;
                let _owner = wait_for_owner_lock(&directory)?;
                let current = this.load(&id)?;
                if current.nonce != observed.nonce || !terminal(&current.phase) {
                    return Err(io::Error::other(
                        "command generation changed before pruning",
                    ));
                }
                let name = format!("{}-{}", id.0, current.nonce);
                validate_garbage_name(&name)?;
                let destination = garbage.join(name);
                match std::fs::symlink_metadata(&destination) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                    Ok(_) => return Err(io::Error::other("command garbage already exists")),
                }
                // A delayed start either holds these locks first and refuses the
                // terminal record, or reloads its now-absent original path later.
                // Atomic removal prevents partial deletion in the active inventory.
                //
                // Not flushed, neither the inventory nor the garbage (#2628).
                // A crash that undoes this rename brings back a finished
                // command: exactly what the inventory held before this pass,
                // which every caller already handles. It can't start again,
                // since IDs are never reused and start wants Prepared, and the
                // next pass prunes it again. The next command's publication
                // flushes this same directory before anything runs, and the
                // generation's forget removes whatever is left. On btrfs the
                // garbage's flush was a full commit, about a dozen per cold run.
                std::fs::rename(&directory, &destination)?;
                std::fs::remove_dir_all(destination)?;
                removed += 1;
            }
            Ok(removed)
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl ProcessControl {
    /// Remove the retired generation of a reusable instance identity, so
    /// identities that never run again leave nothing behind (#678).
    ///
    /// The caller must already exclude other lifecycle operations on `id`, as
    /// an executor pool does for a slot it is retiring. A later `prepare`
    /// publishes a fresh generation, exactly as on a new node. A generation
    /// that may still own a process is refused and kept, and so is any but
    /// `generation`, when the caller names the one it means (#850).
    pub(crate) async fn forget_retired(
        &self,
        id: &InstanceId,
        generation: Option<&super::super::RuntimeGeneration>,
    ) -> io::Result<()> {
        let generation = generation.cloned();
        self.run(id, move |this, id| {
            let directory = this.directory(&id)?;
            let garbage = this
                .root
                .parent()
                .ok_or_else(|| io::Error::other("process owners have no parent"))?
                .join("forgotten-process-owners");
            match std::fs::symlink_metadata(&garbage) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => reap_forgotten(&garbage)?,
            }
            match std::fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
                Ok(_) => validate_directory(&directory)?,
            }
            let _operation = operation_lock(&directory)?;
            let _owner = wait_for_owner_lock(&directory)?;
            let record = this.load(&id)?;
            if !terminal(&record.phase) {
                return Err(io::Error::other("process generation has not retired"));
            }
            if generation.is_some_and(|generation| {
                generation != super::super::RuntimeGeneration::process(&record.nonce)
            }) {
                return Err(io::Error::other(
                    "a successor process generation owns the identity",
                ));
            }
            create_directory(&garbage)?;
            let destination = garbage.join(format!("{}-{}", id.0, record.nonce));
            // Atomic removal from the inventory first: an interrupted delete
            // leaves a private garbage directory, never a partial record.
            std::fs::rename(&directory, &destination)?;
            // The inventory's flush stays. The caller durably deletes
            // records of its own once this returns (the router's route, for
            // one), and a crash that undid this rename after those would
            // leave a launch with no route, a state no crash before the
            // forget can produce.
            sync_directory(&this.root)?;
            // The garbage isn't flushed (#2628). Whatever lands there is
            // deleted at once, so a crash that loses it, or brings it back,
            // loses nothing: `reap_forgotten` deletes what comes back.
            remove_forgotten(&destination)
        })
        .await
    }
}

/// Finish deletions an earlier [`ProcessControl::forget_retired`] began.
///
/// Forgets of different generations run at once (an executor pool forgets
/// each executor as it goes idle) and share this directory, so an entry can
/// vanish under one of them while another deletes it.
///
/// Deleting garbage is never flushed. A generation in the garbage has
/// already left the inventory durably, so a crash that undoes a deletion
/// only brings back garbage, which the next pass deletes again. A flush
/// here cost every executor retirement a filesystem commit (#2628).
fn reap_forgotten(directory: &Path) -> io::Result<()> {
    validate_directory(directory)?;
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        match validate_directory(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        remove_forgotten(&path)?;
    }
    Ok(())
}

/// Delete one forgotten generation's bytes, even while a concurrent
/// [`reap_forgotten`] deletes the same tree (#924).
///
/// Publication into the garbage directory already removed the generation
/// from the inventory, so whichever deletion finishes it, it is gone.
fn remove_forgotten(path: &Path) -> io::Result<()> {
    loop {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            // The other deleter took part of the tree first. Each pass still
            // removes what is left, so this ends once the tree is gone.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(path) {
                    Err(absent) if absent.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(other) => return Err(other),
                    Ok(_) => {}
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn terminal(phase: &OwnerPhase) -> bool {
    matches!(phase, OwnerPhase::Cancelled | OwnerPhase::Retired { .. })
}

fn validate_garbage_name(name: &str) -> io::Result<()> {
    let valid = name
        .strip_prefix("command-")
        .and_then(|value| value.split_once('-'))
        .is_some_and(|(id, nonce)| {
            [id, nonce].iter().all(|value| {
                value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        });
    if !valid {
        return Err(io::Error::other("invalid retired command identity"));
    }
    Ok(())
}

/// Delete what earlier prunes moved into the garbage. Not flushed, for the
/// reason [`reap_forgotten`] gives: every owned command prunes the ones
/// before it, and a flush here cost each of them a filesystem commit even
/// with nothing to delete (#2628).
fn reap_garbage(directory: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("non-UTF-8 retired command identity"))?;
        validate_garbage_name(&name)?;
        validate_directory(&entry.path())?;
        // Atomic publication into this private directory proves retirement.
        // Contents may already be partly removed by an interrupted earlier pass.
        std::fs::remove_dir_all(entry.path())?;
    }
    Ok(())
}
