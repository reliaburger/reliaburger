# Trust No One (Until They Prove It)

In Phase 3 we got our nodes talking. They gossip, they elect leaders, they route traffic. One problem, though: anybody who can reach port 9117 can deploy whatever they like. The gossip protocol trusts every datagram. The Raft log sits on disk in plaintext. The cluster has no idea who's who.

This chapter fixes all of that.

## What we're building

Sesame is Reliaburger's built-in security layer. It's not a sidecar, not a separate binary, not something you bolt on afterwards. It's compiled into the same `bun` binary that runs your containers, and it activates the moment you run `relish init`.

By the end of this chapter, a fresh Reliaburger cluster will have:

- **A CA hierarchy** (root + three intermediate CAs) for signing all certificates
- **Mutual TLS** between every pair of cluster nodes
- **Join tokens** so new nodes prove their right to join
- **API authentication** with scoped, time-limited tokens
- **Secret encryption** so `ENC[AGE:...]` values in your config are decrypted only at runtime
- **Raft log encryption** at rest, so a stolen disk doesn't reveal the log's entries
- **eBPF firewall rules** enforcing which apps can talk to which

Zero configuration required. You get all of it by default.

## The CA hierarchy

Every TLS connection needs certificates, and certificates need a Certificate Authority to sign them. We could use Let's Encrypt or some external CA, but that would mean the cluster can't function without internet access and an external dependency. We want the cluster to be self-contained.

So we build our own PKI. The hierarchy looks like this:

```
Root CA (offline after init)
|
+-- Node CA       signs inter-node mTLS certificates
|
+-- Workload CA   signs SPIFFE workload identity certificates
|
+-- Ingress CA    signs TLS certificates for ingress routes
```

The root CA only exists during `relish init`. It signs the three intermediate CAs, then its private key gets encrypted with `age` and written to a backup file. After that, no cluster node holds the root key.

Each intermediate CA has a specific, narrow purpose. The Node CA can only sign node certificates. The Workload CA can only sign workload identity certificates. This separation means that if an attacker compromises a worker node (which never holds any CA keys), they can't forge certificates for other nodes or workloads.

### ECDSA P-256

We use ECDSA P-256 for all certificates. It's fast, produces small signatures, and every TLS implementation supports it. The `rcgen` crate generates the certificates, and `ring` handles the cryptographic operations underneath.

```rust
let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
```

One line. That's the entire key generation. Rust's type system does the rest — `KeyPair` can only be used in ways that `rcgen` considers safe.

### Key wrapping

The intermediate CA private keys live in the Raft log (so all council members can sign certificates). But you don't want private keys sitting in plaintext, even in consensus state. So we wrap them.

Wrapping means deriving an encryption key via HKDF-SHA256 from a master secret, then encrypting the private key with AES-256-GCM. The wrapped key includes the HKDF salt and nonce — everything a council member needs to unwrap it.

```rust
pub struct WrappedKey {
    pub ciphertext: Vec<u8>,
    pub nonce: [u8; 12],
    pub hkdf_salt: [u8; 32],
    pub hkdf_info: String,
}
```

The `hkdf_info` field binds the derived key to a specific purpose. A key derived with info `"reliaburger-node-ca-wrap-v1"` can't accidentally decrypt something meant for `"reliaburger-workload-ca-wrap-v1"`. This is defence in depth — even if someone gets hold of the master secret, they still need to know which purpose string to use.

## Cluster initialisation

`relish init` is the single most security-critical operation. It generates all root key material in one go.

```bash
$ relish init --cluster-name prod --node-id node-01
```

That normal command now writes `require_mtls = true` into the generated
`reliaburger.toml`. The first Bun therefore loads the identity and refuses to
start cluster mode without it. You don't generate keys and then quietly run
plaintext because you missed one Boolean. If you really need plaintext for an
isolated experiment, you must say `--development-plaintext`; the generated
file and both commands warn you. Subtle, it isn't.

The default goes the same way. `SecuritySection` used to derive `Default`,
which gave `require_mtls` the `bool` default of `false`. So a config that left
out `[security]` got plaintext without anyone asking for it. Now the struct
implements `Default` by hand:

```rust
impl Default for SecuritySection {
    fn default() -> Self {
        Self {
            require_mtls: true,
            master_key_path: None,
            // ... every other field at its ordinary default
        }
    }
}
```

`#[serde(default)]` on the struct means serde fills every missing field from
this `Default` value, not from each field type's own default. That's the Rust
detail that matters here. A missing `require_mtls` key now reads as `true`, and
`bun --cluster` with no identity stops with "run `relish init`". Single-node
`bun` never reads the field, so it's unaffected. Plaintext is now something you
write down, `require_mtls = false`, and nothing gives it to you by omission.

`relish dev create` used to be the awkward exception. Its Lima provisioner
didn't enrol an identity in every VM, so it wrote plaintext configs. It now
reuses the laptop quickstart's bootstrap code: the CA, master key and an
administrator token come from the same `security::prepare_in`, the first VM
gets the first identity, and every other VM enrols with a join token and
`relish join`, exactly as you would by hand. One less special case, and the dev
cluster finally has a registry, which needs mTLS.

Sharing the code at first meant sharing a name, too: every dev cluster's
administrator token was called `laptop-admin`, which is right for the
quickstart and puzzling in `relish token list` on a dev cluster (#930). The
name is what the audit log records for every change made with the token, so
it should say where the token came from. `prepare_in` now takes the name as
a parameter. The quickstart passes its `QUICKSTART_ADMINISTRATOR` constant,
`"laptop-admin"`, and `relish dev create` passes
`format!("dev-{cluster_name}-admin")`. The parameter is a `&str`, a borrowed
string, so the dev caller lends `prepare_in` a reference to a `String` it
builds on the spot and still owns, and the quickstart lends one to a constant
baked into the binary (its type is `&'static str`, a borrow that lasts the
whole program). Neither copies anything into the function.

`relish setup --ssh` then repeated the mistake: it shares the quickstart's
`security::prepare`, so a cluster on servers had a `laptop-admin` too, and
an agent-guided session found it in the timeline (#2557). `prepare` now
asks a small function for the name: `laptop-admin` when the cluster has no
SSH machines, and `format!("{}-admin", spec.name)`, such as
`servers-admin`, when it has. That one returns an owned `String`, because
one of its answers is built on the spot, and `prepare` lends it to
`prepare_in` with `&`.

The first mTLS dev cluster formed a healthy council and then failed every
linearizable read on the leader. Pulls failed, and `relish wtf` said the leader
wasn't the leader. The cause was a timing budget. Our Raft transport opens a
fresh TCP and TLS connection for every RPC, and when openraft checks that it's
still the leader, it gives each follower's heartbeat just `heartbeat_interval`,
150 ms, to answer. `relish dev` VMs run debug builds, and Cargo's dev profile
compiles `ring`, the crypto under rustls, without optimisation. A handshake
between VMs on Lima's user-mode network, plus unoptimised elliptic-curve maths
at both ends, blew the budget every time. The fix is two lines in `Cargo.toml`:

```toml
[profile.dev.package.ring]
opt-level = 3
```

A `[profile.<name>.package.<crate>]` table overrides settings for one
dependency only, so `ring` is optimised while our own code keeps fast debug
builds. We'd already done the same for the SHA-256 and Argon2 crates. Release
builds, which `relish setup --quickstart` uses, were never affected. That
treated the symptom. The cause went later, in
[#928](https://github.com/reliaburger/reliaburger/issues/928): the Raft
transport now keeps a small pool of open connections per peer, so a heartbeat
no longer pays for a handshake at all. Chapter 2's "Keeping Raft connections
open" explains the pool. We kept the `ring` override, since debug builds still
handshake whenever a pooled connection is retired.

The generated master key and security-bootstrap JSON both land as `0600`.
That second file used to land as `0644`, while Bun's loader quite reasonably
refused to read it. The result was security with a certain slapstick quality:
the bootstrap command generated a file the agent rejected. The end-to-end
config test now guards both halves of the contract.

Under the hood:

1. Generate a 256-bit master secret (for HKDF key wrapping)
2. Generate Root CA (ECDSA P-256, self-signed, 10-year lifetime)
3. Generate Node CA, Workload CA, Ingress CA (each signed by Root, 5-year lifetime)
4. Generate an `age` keypair for secret encryption
5. Wrap all intermediate CA private keys with the master secret
6. Issue the first node's certificate (signed by Node CA, 1-year lifetime)
7. Seal the root CA private key into the operator's backup, write it where
   `--root-backup` says, and check it opens
8. Drop the root CA private key from memory

Notice what none of these steps does: mint a join token. An earlier version did,
and printed it in the summary. We took it out, and the reason is worth a
paragraph because it's the whole point of the next section. A join token now
names the one node it may enrol, and `init` cannot know the id of a node you
haven't added yet. So it mints nothing and tells you how to mint one once the
cluster is up.

The output tells you everything you need:

```
Cluster initialised.

  Cluster name:    prod
  Root CA:         serial 0x01
  Node CA:         serial 0x02
  Workload CA:     serial 0x03
  Ingress CA:      serial 0x04

  IMPORTANT: The root CA key is only in this backup:
    /media/usb/prod-root-backup.age

  Move it off this node and keep it offline. Losing it means a
  full PKI re-bootstrap the next time a CA needs the root.

  To enrol another node, start this one, then mint a token bound
  to that node's id:
    relish join-token create --node-id <node-id>
```

## A root backup you hold

The root CA wasn't always offline, and how it got there is worth telling.
The first `relish init` sealed the root key to the cluster's own `age` key and
wrote it next to `master.key` as `prod-root-ca.age`. That key's private half is
wrapped with the master key and stored in the security state. So the file
opened for anyone holding the master key *and* the cluster's state, which is
to say anyone with root on the node where init ran. That's a backup for the
cluster, not for you. And the cluster's `age` keys rotate: the first version
of `relish secret rotate --finalize` quietly threw away the very key the file
was sealed to, and we had to make it keep that one (F04 R0). A backup that
depends on a key the system rotates has an expiry date nobody wrote down.

What does an operator actually want? The root key and its certificate, in a
file they keep somewhere far from the cluster, that opens with something only
they hold. We first built that as a second step, `relish ca backup`, which ran
on the init node and copied the root out of `prod-root-ca.age` into a file
sealed to a passphrase. But the original file stayed on the node. The design
said "offline after init" and the node said otherwise. An audit flagged it
(#709), and the maintainer chose the strict fix: the root key goes *only* into
the operator's backup, and `relish init` refuses to finish until it has
written one.

Now init asks where the backup goes and what seals it:

```bash
$ relish init /etc/reliaburger --cluster-name prod \
    --root-backup /media/usb/prod-root-backup.age
Passphrase for the root CA backup:
Again:
```

The decision about *where* is the interesting part, because each way of making
a cluster runs in a different place. `relish init` runs on a node, so any
default file would put the root back on the node: at a terminal it asks, and
without one it refuses and names the flags. The flags themselves become a
small decision table:

```rust
let target = match (recipient, passphrase_file) {
    (Some(recipient), _) => BackupTarget::Recipient(recipient),
    (None, Some(file)) => BackupTarget::Passphrase(PassphraseSource::File(file)),
    (None, None) if terminal => BackupTarget::Passphrase(PassphraseSource::Prompt),
    (None, None) => return Err(no_destination()),
};
```

The third arm has a *match guard*: `if terminal` after the pattern means the
arm only matches when the condition holds too, and otherwise matching falls
through to the next arm. The compiler still checks the table is complete, and
it can't see inside guards, which is why the last arm has to be there.

`relish setup --ssh`, the laptop quickstart and `relish cluster create
--bare-metal` run on the operator's own machine and promise never to ask
anything, so an agent or cloud-init can run them. They seal the backup to a
fresh `age` identity and write that identity to `~/.reliaburger/root-backup-keys/`,
apart from the backup, then print both paths and say to move them offline.
No node and no RBSEED stick ever gets either. On a laptop cluster the laptop
is both the operator and the nodes, so the root is offline only in name, and
the output says so plainly rather than pretend.

Whichever path, nothing is reported until the file on disk has been opened
again and checked:

```rust
BackupDestination::FreshIdentity { path, identity } => {
    let key = age::x25519::Identity::generate();
    // ...write the sealed backup, then the identity, owner-only...
    let written = read_back(path)?;
    check_opens(&written, &BackupOpener::Identity(key), backup, path, now)
}
```

The order of the two writes matters more than it looks. Both open with
`create_new`, which refuses to replace a file that's already there, so a
failed attempt must not leave anything behind that blocks the retry. The
first version wrote the identity first: a backup directory that didn't exist
left an identity with no backup beside it, and the operator's second try
failed on that file. Now the backup goes first, and if the identity can't be
written the backup is removed again. A test makes each of the two writes fail
in turn and checks that nothing is left over.

`relish init` writes the backup *before* the master key, the state or the
config, so if the backup can't be written, there's no half-made cluster
without a root. A recipient seal is the one case it can't open, having only
the public key, so there it checks the file is an `age` file sealed to a
recipient. Removing the on-node file also let us undo F04 R0: nothing is
sealed to a cluster key any more, so `relish secret rotate --finalize` retires
every old key, generation 0 included. `relish ca backup` became a re-seal: it
reads one backup (`--from`) and writes another, to a new passphrase or
recipient, and never reads anything from a node, because there's nothing there
to read.

The root key lives with the operator. It never goes into Raft, and no node
keeps it. Intermediate rotation (chapter 10) unseals this backup on the
operator's machine and signs a request the cluster made, so the root key
never touches the cluster. That's why this backup has to be good. It's the
only copy there is.

### The file is just an age file

The sealed file is ASCII-armoured `age`, so `age -d` opens it as well as
`relish` does, and inside is plain JSON with the certificate and key in PEM.
We could have invented our own envelope (we already have AES-GCM and Argon2id
lying around), but a backup you may need in ten years should open with a
standard tool. With a passphrase, `age` uses scrypt and calibrates its cost to
about a second on the machine that seals it, and we refuse passphrases
shorter than 12 characters.

The JSON is a `RootBackup` (in `src/sesame/root_backup.rs`): format tag,
cluster, trust domain (the cluster name, which is the SPIFFE trust domain),
fingerprint, expiry, certificate and key. It doesn't `#[derive(Debug)]`. A
derived `Debug` prints every field, and one stray `{backup:?}` in an error
message would put the root key in a log. So we write the trait by hand:

```rust
impl std::fmt::Debug for RootBackup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootBackup")
            .field("cluster", &self.cluster)
            .field("fingerprint", &self.fingerprint)
            // ...
            .field("private_key_pem", &"<redacted>")
            .finish_non_exhaustive()
    }
}
```

`impl Trait for Type` is how Rust attaches an interface to a type, roughly
what Go does implicitly when a type has the right methods, except that Rust
makes you say it. `#[derive(...)]` is the compiler writing that `impl` for
you. Here we'd rather it didn't.

Opening the file needs the right kind of key, and `age` tells you which kind
from the header. Since `age` 0.11 a passphrase is an identity like any other
(`age::scrypt::Identity`), and the decryptor is one opaque type with an
`is_scrypt()` question on it. We match on the answer and the opener at once:

```rust
let mut reader = match (decryptor.is_scrypt(), with) {
    (true, BackupOpener::Passphrase(passphrase)) => {
        let identity = age::scrypt::Identity::new(passphrase.clone());
        decryptor
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .map_err(|e| open_failed(&e))?
    }
    (false, BackupOpener::Identity(identity)) => decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| open_failed(&e))?,
    (true, BackupOpener::Identity(_)) => return Err(RootBackupError::NeedsPassphrase),
    (false, BackupOpener::Passphrase(_)) => return Err(RootBackupError::NeedsIdentity),
};
```

Matching on a tuple lays out all four combinations as a table, and the
compiler checks that the table has no holes. Add a third kind of opener and
this stops compiling until you've said what happens. Why check the header at
all, when `decrypt` would just fail with the wrong key? Because "no matching
key" doesn't tell an operator at 3am that they passed an identity file to a
passphrase backup. The two `Needs...` errors do.

`std::iter::once(&identity as &dyn age::Identity)` is worth a second look.
`decrypt` takes any iterator of *trait objects*: references to "something that
implements `Identity`", with the concrete type erased. `as &dyn age::Identity`
does the erasing, and `once` makes a one-item iterator. It's how Go would pass
an interface value, except that in Rust you ask for the indirection out loud.

The passphrase itself travels as a `SecretString`, from the `secrecy` crate
that `age` re-exports. It has no `Display`, its `Debug` prints nothing useful,
and it wipes its memory when dropped. Reading the value takes an explicit
`.expose_secret()`, which is easy to search for. At the terminal, `relish`
turns echo off with `termios` before asking, and turns it back on whether or
not the read worked.

### The backup has to outlive the library

An operator files the backup away and may not open it for years, by which
time we'll have bumped `age` a few more times. The 0.2.2 bump from `age` 0.10
to 0.11 (by way of 0.12, as chapter 15 explains) rewrote the API we just walked through, so we checked in backups that
an `age` 0.10 build sealed, one to a passphrase and one to a recipient, under
`tests/fixtures/age/`. The tests `a_passphrase_backup_sealed_by_age_0_10_still_opens`
and `a_recipient_backup_sealed_by_age_0_10_still_opens` open and verify them on
every build. A round-trip test can't catch this: it seals and opens with the
same version, so a format change on both sides passes. The same fixtures pin
the `ENC[AGE:...]` secrets apps carry in their config.

We did it again before 0.4.0's move from `age` 0.11.5 to 0.13
([#2568](https://github.com/reliaburger/reliaburger/issues/2568)). The 0.11.5
build sealed a second set under `tests/fixtures/age/0.11/`, this time with the
operator key file `relish secret keygen` writes, and the tests that open them
(`..._sealed_by_age_0_11_still_opens` and friends) passed on 0.11.5 before the
bump and on 0.13 after it. The other direction matters too: a node or an
operator's tools may still run the old build. A test checks that whatever we
seal today is plain age v1 with one `X25519` stanza in its header, which every
release since 0.10 reads. (age sometimes adds a stanza tagged `...-grease`
with random contents. It's there to keep readers honest about skipping stanza
types they don't know, so the test skips it too.)

### Verifying without a cluster

A backup you've never checked is a hope. `relish ca verify` opens one and
checks it offline:

```bash
$ relish ca verify prod-root-backup.age --fingerprint sha256:0123...
```

`RootBackup::verify` refuses, in this order:

- a key whose public half isn't the certificate's subject key, or a
  certificate that its own key doesn't verify (that's an intermediate, not a
  root);
- a recorded fingerprint that isn't the certificate's, so the metadata can't
  lie about what's inside;
- a root whose fingerprint isn't the one you passed, the `sha256:` value
  `relish init` printed and every joiner pinned. That's how a backup of
  another cluster gets caught;
- a root that has expired.

`relish init` and `relish ca backup` run the same checks on what they wrote
before they report success, so neither leaves a file that `verify` would
refuse.

The tests follow the plan's list. A passphrase round trip opens what it
sealed and verifies. A wrong passphrase doesn't open the file. A key swapped
in from another root fails with `KeyMismatch`. A root checked one second past
its `notAfter` fails with `Expired` (we pass the clock in rather than forge a
certificate from the past). A second cluster's backup, otherwise perfect,
fails with `ForeignRoot`. Around those sit a few more: an intermediate passed
off as a root, a tampered fingerprint, a recipient-sealed file that only its
identity opens, and `Debug` output with no key in it. For #709 we added the
ones that matter most: no file `relish init` leaves on the node contains the
root key's bytes (the test walks the whole directory and searches every file),
init without a terminal refuses without a destination, and a backup that can't
be written leaves the init directory empty.

## Join tokens and node certificates

New nodes join by presenting a join token:

```bash
$ relish join --token rbrg_join_1_a7f3b9c2... --node-id node-02 \
    --ca-fingerprint sha256:0123... https://10.0.1.5:9117
```

Port 9117 is the member's agent API. Port 9443 is the gossip seed that belongs
in the joining node's `[cluster].join` configuration; pointing the HTTPS client
at it can't work.

The token is a 256-bit random value, SHA-256 hashed for storage. The cluster never stores the plaintext — only the hash goes into Raft. When a new node presents a token, the council hashes it and compares against stored hashes. If it matches, isn't expired, hasn't been consumed, and names the very node id in the request, the council marks it as consumed and issues a node certificate.

One more check sits in front of that (#2050). Raft numbers its members with a `u64`, and we derive it from the node name with djb2 so every node can compute every peer's id. djb2 mixes short names badly: for any shared prefix, a name ending `c0` and one ending `ar` hash the same (33 × 99 + 48 = 33 × 97 + 114). Two nodes under one Raft id merge in the council directory, so if voter `worker-c0` died, a healthy `worker-ar` would fill its slot and the council would never replace the dead voter. A join is therefore refused when its Raft id matches a different node that has held a certificate or been retired, and the error names the node it clashes with. The pre-check in `check_join_token` gives the quick answer; the state machine repeats it when it consumes the token, so two joins racing each other can't both win, and again whenever it allocates a serial for a node leaf. Widening the hash would fix the cause, but every node derives every id, so that's a protocol change for another release.

The name itself has a shape too. `[node] name` must be one DNS label (#2394), and the join path checks the same rule in three places: `create_join_token` won't mint a token for any other name, `check_join_token` refuses it on the leader, and `enrol` refuses it on the joining machine before it dials anyone, so a typo never spends a token. All three call `validate_node_id`, so the rule lives in one function.

There's a subtlety in *who* issues the certificate. A brand-new node has nothing: no CA, no replicated state, no way to validate anyone. So it can't issue its own cert. Instead it asks an existing member. `relish join` POSTs to that member's `/v1/cluster/join` endpoint, which validates the token and signs the joiner a certificate, returning a bundle with the new cert plus the Node CA and Root CA certificates the joiner needs to verify future peers. The joiner writes all of that into its identity directory (the same `sesame::identity_store` layout the bootstrap node uses) and restarts. On the way back up it loads the identity and its listeners come up speaking mTLS.

Read that again, though, and one word should worry you: *returns*. An earlier version of this flow had the issuer generate the joiner's keypair and post the private key back in the bundle. That's a private key travelling over the wire and sitting in the issuer's memory — a key that's supposed to be the one thing only the joiner ever holds. So we changed it. The joiner now generates its own keypair locally and sends only a **CSR** (a certificate signing request: a public key plus the identity it's asking to be certified for, signed by the matching private key to prove possession). The issuer signs the CSR and returns just the leaf certificate. The private key never leaves the joining node. This is the same shape as the workload-identity flow from Chapter 10, and for the same reason: a key you never transmit is a key you can't leak in transit.

The issuer takes exactly one thing from the CSR — its public key. Every other field of the certificate, the node-id SAN in particular, it rebuilds from the id *it* validated. And validation is the load-bearing word: the token is minted for one id, and the request must ask for exactly that id. A token created for `node-05` cannot obtain a `node-01` certificate, no matter what the CSR or the request body claims — the mismatch is refused before the CA key is ever touched. So a joiner that stuffs a rival node's id into its CSR gets nothing; the request is a request, not an instruction, and it's a request the token has to have authorised in the first place.

That endpoint is one of the few public routes: a joiner has no bearer token yet, so the join token in the request body *is* the credential. Which raises an obvious question — if the joiner can't verify anyone yet, how does it know it's talking to the real cluster and not an imposter handing out a poisoned CA? It doesn't, on first contact. This is trust-on-first-use, the same model as SSH. The mitigation is the fingerprint: `relish join` prints the `sha256:` fingerprint of the root CA it received, and `--ca-fingerprint sha256:...` refuses the bundle if it doesn't match. Compare it against what `relish init` printed and an imposter is caught before a single byte is written to disk. The token's 15-minute, single-use lifetime keeps the replay window small.

For a long time the pin was optional, and that was the gap the November 2026 audit found (#2410). Without `--ca-fingerprint`, `relish join` pinned whatever CA came back and sent the token over a connection that CA vouched for, silently. An imposter didn't need to fool the operator, only to answer first, and then it could spend the token against the real cluster. Every documented command already passed the flag, so the fix makes the documented habit the rule: clap's `required_unless_present = "insecure_trust_first_ca"` refuses the command without a pin, and the opt-out has a name nobody types by accident. With the opt-out, `enrol` prints the fingerprint it was offered on stderr before the token leaves the machine, so even then the operator sees what they're trusting.

So how do you add a node? Mint a credential for it, explicitly, naming the id
it will enrol as:

```sh
JOIN_TOKEN="$(relish --ca-cert root-ca.crt --token "$ADMIN_TOKEN" \
  join-token create --node-id node-02 --ttl 15m)"
```

`relish token create` still means an **API bearer token**. `relish join-token
create` means a short-lived credential that can enrol exactly one node. The
hyphen is doing useful security work here: operators and scripts can't quietly
confuse two secrets with very different powers.

`--node-id` is mandatory, and it's the crux of the impersonation guard. The
token isn't a blank cheque that enrols *a* node; it's bound to *this* node id,
and the join handler refuses any request that asks for a different one. Without
that binding, an Admin who minted a token for a throwaway worker could — or
could be tricked into letting someone — turn it into a certificate for a
council member's id, which the bound Raft verifier from later in this chapter
would then accept as that member. Binding the id at mint time closes the gap:
the token can only ever enrol the node it was written for.

The CLI parser turns `15m` into seconds and rejects anything below one second
or above one hour. The Admin-only handler generates the random plaintext,
commits a `JoinToken` containing only its SHA-256 hash, expiry, and bound node
id to Raft, and prints the plaintext after that write succeeds. If the request
lands on a follower during an election it returns an error without the
plaintext. Point the retry at the current leader. No orphan token, no
optimistic success, no creative archaeology in the Raft data directory. Nice
and boring.

After that, every internal TCP connection between cluster nodes uses mutual TLS. Raft and reporting require node certificates. Peer API clients present the same identity too, although the API listener also accepts certificate-less Relish and browser connections because those authenticate with a bearer token or session cookie. Both peer sides verify the Node CA chain and the live revocation list. A plain TCP connection to one of these TLS ports gets rejected immediately.

### Where the node's certificate actually lives

For a long time, the honest answer was: nowhere. `initialize_cluster()` issued the first node's certificate and returned it, and the caller printed a summary and dropped it on the floor. The join path was worse — the council issued a certificate for the new node and then threw it away. All the PKI machinery worked; the output just never landed anywhere a listener could load it from. We only noticed when we sat down to wire mTLS into the Raft listener and asked the obvious question: which file do I read the key from?

The fix is `sesame::identity_store`, a small module that owns one directory:

```text
{data_dir}/identity/
  node.crt      # this node's certificate (PEM)
  node.key      # this node's private key (PEM, mode 0600)
  node-ca.crt   # the intermediate that signed it
  root-ca.crt   # the trust anchor
  meta.json     # node_id, serial, CA generation, validity window
  node.bundle.json  # the complete identity in one file (mode 0600)
  bundle.committed  # commit marker, written last on first install
```

The last two files arrived later, and we'll get to why in a moment.

`relish init` now writes this for the bootstrap node, fills the `[security]` section of the generated `reliaburger.toml` so `bun` knows where to look, and enables the mTLS requirement in that same file. Two details are worth stealing for your own projects. First, the private key is written with `atomic_write_mode(path, data, Some(0o600))` — the permission is set on the temp file *before* the rename, so there is never a moment when the key sits at its final path world-readable. Second, `load()` returns `Result<Option<NodeIdentity>, _>`, not a bare `Result`. A missing identity isn't an error; it's a state ("this node hasn't enrolled yet") that the caller matches on explicitly. Rust makes the three outcomes — loaded, absent, corrupt — impossible to conflate, which is exactly what you want for a file that decides whether your listeners speak TLS.

`init` also prints the root CA fingerprint (`sha256:...`). Keep it. When a joiner enrols later, `relish join` prints the fingerprint of the root CA it received, and those two strings matching is your defence against handing a node's trust to the wrong cluster.

### One token, one certificate

Look back at how the issuer handled a token: check it's unused, mark it consumed, then allocate a serial and sign. Three steps. On a single-threaded toy that's fine. In a real cluster it's a race waiting to happen. Two nodes fire the *same* leaked token at two different members at the same instant. Both members read the replicated state, both see the token as unused, both sail past the check, and now one token has minted two certificates with two serials. Not catastrophic on its own, but it's a duplicate-issuance bug in the part of the system whose entire job is to say "no" precisely.

The fix is to make "check unused, mark consumed, allocate serial" a single indivisible operation. We already have a machine that does exactly one thing at a time in a total order across the whole cluster: the Raft log. So we added one log entry, `ConsumeJoinToken`, that does all three inside the state machine:

```rust
RaftRequest::ConsumeJoinToken { token_hash } => {
    let Some(token) = /* find by hash */ else {
        return Some(CouncilResponse::Refused { reason: "join token not found".into() });
    };
    if token.consumed {
        return Some(CouncilResponse::Refused { reason: "join token already consumed".into() });
    }
    token.consumed = true;
    let serial = self.state.security_state.next_serial;
    self.state.security_state.next_serial += 1;
    return Some(CouncilResponse::JoinTokenConsumed { serial });
}
```

Because every node applies the log serially, exactly one entry for a given token finds it unconsumed. That entry gets a `JoinTokenConsumed { serial }`; the racer's entry, and every retry, gets `Refused`. The issuer only signs *after* this returns a serial, so a token that lost the race never produces a certificate. One token, one cert — enforced by consensus, not by hope.

A word on the name. This entry was born as `ConsumeJoinTokenForIssue`, because `ConsumeJoinToken` was taken by the older entry that only marks a token consumed. After the fix, the older entry had one caller left: the API handler behind revoking a node's join tokens. So two entries with nearly the same name did different things, and the plainer name belonged to the one that wasn't the join. Before 1.0 we swapped them round ([#3403](https://github.com/reliaburger/reliaburger/issues/3403)): the marker is `RevokeJoinToken`, and the join is `ConsumeJoinToken`. A variant's name is what the log stores, so a rename is a format change like any other. You do it before anybody has a log worth keeping.

The `Option<CouncilResponse>` return is Rust's way of saying "this entry might carry a verdict back to whoever proposed it". Most log entries return `None` (applied, nothing to report). This one returns `Some(...)` so the proposer learns which serial it won, or why it was turned away, without racing to read shared state back — the same pattern the plain serial allocator already used.

One more thing changed while we were in here. The old code hard-coded the issuer's distinguished name as a string literal when it rebuilt the CA for signing. If that string ever drifted from the actual Node CA's subject, the issued leaf wouldn't chain. We now derive it straight from the stored CA certificate with `ca::issuer_params_from_der`, so the issuer field always matches the CA that's really in the trust store.

That helper used to be one call to rcgen's `CertificateParams::from_ca_cert_der`. rcgen 0.14 removed it in favour of `Issuer::from_ca_cert_der`, which is fine for signing but keeps the CA's name and validity private, and we need the validity to clamp each leaf. So we read what an issuer needs off the certificate ourselves with `x509-parser`: the subject name, the validity window and the subject key identifier. The name is the fiddly one. A verifier compares the leaf's issuer with the CA's subject byte for byte, so each attribute keeps its original ASN.1 string type (a `UTF8String` stays a `UTF8String`, a `PrintableString` stays printable). Re-encode one as the wrong type and the names look identical when printed but don't match. The test `a_leaf_signed_with_issuer_params_rebuilt_from_the_ca_der_chains_to_that_ca` compares the raw bytes and runs the chain through rustls's own verifier, because that's the kind of break that would otherwise only show up as a failed handshake.

### Naming the issuer by key

Our own clients never noticed the next bug. rustls chains certificates by name and signature, so every TLS test we had was green. Then a claims evaluation pointed a Python 3.13 client at the API and got this:

```text
certificate verify failed: Missing Authority Key Identifier
```

Python 3.13 turned on OpenSSL's strict X.509 mode by default, and strict mode holds you to RFC 5280: every certificate a CA issues must carry an authority key identifier (AKI), which is the issuer's subject key identifier (SKI) copied into the child. It's how a verifier picks the right parent when two CAs share a name, which is exactly what a CA rotation produces. We had the SKI on every CA. We just never asked for the AKI, because rcgen leaves `use_authority_key_identifier_extension` off unless you turn it on. Six functions signed certificates, and not one of them did.

We could have set the flag in six places, and the seventh signer would have forgotten it. So there's now one way to issue:

```rust
pub(crate) fn sign_as_issuer(
    mut params: CertificateParams,
    subject_key: &impl rcgen::PublicKeyData,
    issuer_params: &CertificateParams,
    issuer_keypair: &KeyPair,
) -> Result<rcgen::Certificate, rcgen::Error> {
    params.use_authority_key_identifier_extension = true;
    params.signed_by(
        subject_key,
        &Issuer::from_params(issuer_params, issuer_keypair),
    )
}
```

`mut params` takes the params by value and lets this function change its own copy; the caller gave them up, so nothing it holds changes underneath it. `&impl rcgen::PublicKeyData` means "a reference to any type that implements this trait", and the compiler generates one version of the function per type, much like a C++ template and unlike a Go interface, which dispatches at runtime. We need that because the subject key is a `KeyPair` when we made the key ourselves and a CSR's public key when a joining node did.

Why not set the flag in the shared `node_cert_params`? Because it's also tempting to reuse params for a CSR, and rcgen refuses to serialise a CSR with the flag set. An AKI names the signer, and a CSR doesn't have one yet.

The byte-for-byte promise holds after a restart because of the helper in the last section. `issuer_params_from_der` reads the SKI off the stored CA certificate and pre-specifies it as the key identifier, so rcgen copies those bytes instead of hashing the key again. That matters for a rotated intermediate too: its leaves name the new key, not the old one, and `leaves_from_a_rotated_intermediate_name_the_new_key_not_the_old_one` checks both directions.

The unit tests parse every kind of issued certificate and compare the two identifiers. `tests/suite/strict_tls_verifier.rs` goes further and runs the real thing: `openssl verify -x509_strict` over the node, ingress and workload chains, and `openssl s_client -x509_strict` against a live API listener, trusting only the root. It first checks that the same `openssl` refuses a leaf with no AKI, because not every `openssl` on a developer's `PATH` is OpenSSL (macOS ships LibreSSL). An `openssl` that can't refuse the bad chain proves nothing when it accepts the good one, so the test says so and leans on the unit tests. (That control earned its keep immediately. The first draft read the error from the wrong stream, decided no strict `openssl` existed, and passed without checking anything.)

There's a catch for clusters that already exist. A leaf picks up the extension at its next renewal, but the Node, Workload and Ingress CAs were signed at `relish init`, and they're in the chain too. Strict verification checks every certificate below the trust anchor, so a client that trusts only the root keeps refusing until `relish ca rotate` replaces the intermediate, or you start a fresh cluster.

One thing the AKI doesn't change: a node certificate names the node, not its address. Python's default context also checks the hostname, so connect with `server_hostname` set to the node's id. Give it `127.0.0.1` and it now fails for an honest reason, `IP address mismatch`. `relish` doesn't hit this because it verifies the chain and never the name.

Never the name, though, turned out to be too little. The operator gives `relish` the *root* CA, and the root signs the Workload and Ingress CAs too. Their leaves carry the server-auth usage, and a workload holds its own key in `/run/reliaburger/identity/`. So anything with a workload identity that could answer the operator's connection to port 9117 passed the handshake, and `relish` sent it the bearer token on the first request ([#2396](https://github.com/reliaburger/reliaburger/issues/2396)). The node side never had this problem, because it pins the Node CA. The CLI keeps the root as its anchor, so a saved context survives a `relish ca rotate --role node`, and adds one check after the chain walk in `src/relish/tls.rs`:

```rust
if crate::sesame::mtls::node_id_from_leaf(leaf).is_none() {
    return Err(rustls::Error::InvalidCertificate(
        rustls::CertificateError::Other(rustls::OtherError(Arc::new(NotANodeCertificate))),
    ));
}
```

Only the Node CA puts a `spiffe://reliaburger/node/<id>` URI SAN on a leaf. A workload's SAN is rebuilt by the CA from its spec, an ingress leaf has DNS names only, and webpki refuses a path whose issuer isn't a CA, so a workload's key can't mint a node-looking leaf of its own. `rustls::OtherError` wraps any `std::error::Error` in an `Arc`, which is how a custom verifier hands rustls a reason of its own: `NotANodeCertificate` is a one-line `thiserror` struct whose message reaches the operator as "the server's certificate is not a cluster node's". `cluster_client_refuses_a_workload_certificate_under_the_same_root` and its ingress twin start a TLS server with each kind of leaf and check both that the call fails and that no `Authorization` header arrived.

### Binding a connection to a node

Chapter 10 pins the client verifier to the Node CA: a peer must present a valid, unrevoked certificate that the Node CA issued. That stops outsiders cold. It does *not* stop one cluster node from impersonating another. Node B holds a perfectly valid Node-CA certificate. If B connects to A pretending to be C, the CA-pin check is happy — B's cert is genuine. We just never asked "genuine as *whom*?"

To ask that, the verifier needs two things: a name to expect, and a name inside the certificate to check against. The name inside the certificate is the node-id URI SAN we started issuing, `spiffe://reliaburger/node/<id>`. The name to expect is whichever node we meant to dial. On the Raft transport that's easy — openraft hands the connection factory the target's `CouncilNodeInfo`, which carries the peer's node id — so we build a per-target verifier bound to that id:

```rust
if let Some(expected) = &self.expected_node_id {
    let presented = node_id_from_leaf(end_entity).ok_or(/* no SAN → reject */)?;
    if &presented != expected {
        return Err(/* wrong node → reject */);
    }
}
```

Now a valid certificate for node C, presented when we dialled node A, is rejected: the SAN says C, we expected A. A certificate with no node-id SAN at all is rejected too — under binding, absence is mismatch. The property jumps from "some valid node" to "the specific node I meant to reach". (The reporting transport dials by address without a target id to hand the verifier, so it keeps the CA-pin-plus-CRL guarantee; binding lives where the id is known.)

Binding answers "is this the node I dialled?". The Raft *listener* has the opposite question: is the node that dialled me one I should listen to? A valid certificate only proves the caller is some node of this cluster, and every worker has one. A council member answers from its own Raft membership. A node with no seat used to answer "anyone", and that let one compromised worker feed every seatless node a fake council, tokens and CA included (#2397). The fix takes the council's voters out of the one exchange that's authenticated before a node has any Raft state: the join. The join bundle carries them, `relish join` saves them as `council.json` next to the certificate, and the listener on a seatless node now serves a voter of that council under its own certificate and nobody else. Chapter 2's council membership section has the details.

### Naming the address, but only one we saw

Fixing the authority key identifier got the same Python 3.13 client one error further. Strict mode also checks the server's name, and someone who connects with `https://10.0.0.5:9117` is asking for an address, so the certificate has to carry that address as an IP SAN. Ours carried the node-id URI and DNS names, and no address at all, so the client refused with "IP address mismatch" ([#1508](https://github.com/reliaburger/reliaburger/issues/1508)). `relish` never noticed because it binds to the node id, not the address.

The tempting fix is to let the joiner say which address it has. That's the mistake from the workload signer again: a node that can choose its own SANs can claim another node's address, and a client that connects by address would then trust it. So the address comes from where the issuer saw the request come from, the TCP source the API server already records for the audit log, and never from the CSR:

```rust
let mut params = node_cert_params(node_id, serial, lifetime)?;
if let Some(address) = address.filter(|address| names_a_machine(*address)) {
    params.subject_alt_names.push(SanType::IpAddress(address));
}
```

`address` is an `Option<IpAddr>`, and `filter` keeps it only when the closure says yes, so loopback and `0.0.0.0` never make it into a certificate: they'd name the client's own machine. A node behind NAT gets no IP SAN, and clients go on using the node id as the server name.

Two cases needed more than that. The first node's certificate comes from `relish setup` before any peer has seen it, and it lasts a year, so waiting for a renewal would mean waiting a year. And the leader renews its own certificate through its own API, which it used to reach on loopback. Now Bun dials itself at the address it advertises, and its renewal worker renews once, early, whenever its certificate doesn't name that address. That catches the first node, and a node whose address has changed, with the same check. Once per address, because the issuer may still leave the address out (that NAT case), and a node that asked every second would never stop.

### Installing the bundle without half-doing it

Each identity file is already written atomically — temp file, then rename — so no single file is ever truncated. But a node's identity is *five* files, and a crash between the second and third rename leaves a directory that looks populated and is quietly broken: a certificate from the new enrolment, say, beside a CA from the old one. Load that and your listeners come up with an identity that doesn't chain.

The cheap, robust fix is a commit marker. `save` clears the marker first, writes all five files, and writes the marker *last*. `load` refuses any directory that has identity files but no marker — that's a crash caught mid-install — and, for good measure, re-checks that the leaf actually chains to the CA chain before handing the identity back:

```rust
if !marker_path.exists() {
    return Err(IdentityStoreError::PartialBundle);
}
// ... read the five files ...
cert::validate_chain(&certificate_der, &node_ca_der, &root_ca_der)
    .map_err(|e| IdentityStoreError::InconsistentBundle { reason: e.to_string() })?;
```

A half-installed bundle now fails loudly at load instead of silently running degraded. It's the filesystem equivalent of the Raft trick above: make the "it's ready" signal a single thing that lands last, so partial states are detectable.

That worked for the first install and broke on the second. Once certificates renew (more on that shortly), the store has to *replace* an identity, not just create one. Clear the marker, write `node.crt`, fail on `node.key`, and the node that had a perfectly valid identity a second ago now refuses to start. A recoverable write error became a re-enrolment. So the authoritative copy is now a single `node.bundle.json` holding the leaf, key, CA certificates and metadata, replaced with one atomic rename. Readers see the old complete identity or the new one, never a mixture. The PEM files are still written, but only as exports for operators and tools like `relish --ca-cert`; Bun loads the snapshot. The marker survives to catch an interrupted *first* install, and `load` validates the chain and the key's match to the leaf every time.

### A connection that never finishes

The accept side of a network listener has a quiet failure mode: a peer connects, sends two of the four length-prefix bytes, and then just... stops. It never sends more, never closes. The `read_exact` for the rest of the frame blocks forever, and the task handling that connection is pinned for the life of the process. Do it a few thousand times and you've exhausted the node without sending a single valid byte.

The frame-size cap doesn't help here — the attacker never claims a large frame, they just never finish a small one. What's missing is a clock. So every accept-side connection on the Raft and reporting listeners now runs its handshake and framed read under a `tokio::time::timeout`:

```rust
let _ = tokio::time::timeout(RAFT_ACCEPT_DEADLINE, async {
    if let Ok(tls_stream) = acceptor.accept(stream).await {
        handle_raft_rpc(tls_stream, raft).await;
    }
}).await;
```

A peer that stalls is dropped when the deadline fires, and the task is freed. `tokio::time::timeout` wraps any future and races it against a timer, returning `Err` if the timer wins — a much better tool than trusting TCP's own timeouts, which are measured in minutes and aren't really yours to set. The outbound side already had a connect timeout; this closes the same gap on the way in.

When the Raft transport later started keeping connections open ([#928](https://github.com/reliaburger/reliaburger/issues/928), Chapter 2's "Keeping Raft connections open"), one deadline per connection no longer fit, because a healthy connection now carries many requests. So the clock split in three. The handshake keeps `RAFT_ACCEPT_DEADLINE`, so does each request, and the wait for the *next* request gets its own idle timeout. A stalled peer still pins a task for a bounded time; the bound is just counted per request now.

### A number is a promise, not a fact

That fixed the clock. There were two more bounds missing on the same listener, and both come from the same habit: believing what a stranger tells you.

Here's the original frame read. It looks fine:

```rust
let len = u32::from_be_bytes(len_buf) as usize;
if len > MAX_RAFT_RPC_SIZE {
    return None;
}
let mut payload = vec![0u8; len];
stream.read_exact(&mut payload).await.ok()?;
```

There's a cap, the cap is checked, and an oversized frame is rejected. So what's wrong? `vec![0u8; len]` allocates `len` bytes *before* a single byte of payload has arrived. Snapshots can legitimately be large, so `MAX_RAFT_RPC_SIZE` is 64 MiB. Send four bytes saying "64 MiB incoming" and the node hands you 64 MiB of memory for the privilege. Send four bytes a hundred times and it's 6.4 GiB. The cheapest possible attack: four bytes.

The fix is to let the buffer grow with reality rather than with the claim:

```rust
let mut payload = Vec::new();
let mut chunk = vec![0u8; FRAME_CHUNK_SIZE.min(len.max(1))];
let mut remaining = len;
while remaining > 0 {
    let want = remaining.min(chunk.len());
    stream.read_exact(&mut chunk[..want]).await.ok()?;
    payload.extend_from_slice(&chunk[..want]);
    remaining -= want;
}
```

A liar now costs one 64 KiB chunk. An honest peer sending a real snapshot pays the same total, just in instalments — `Vec` grows geometrically, so the reallocation cost is amortised and nobody notices. The declared length still bounds the loop, so it's not useless; it's just no longer taken as an instruction to allocate.

The third bound is *how many* connections exist at once. Each one is capped in time and in size now, but nothing stopped a peer opening ten thousand of them. So the accept loop holds a semaphore permit for the lifetime of each connection:

```rust
let connections = Arc::new(Semaphore::new(max_connections));
loop {
    let permit = connections.clone().acquire_owned().await?;
    let (stream, _peer) = listener.accept().await?;
    tokio::spawn(async move {
        let _permit = permit;   // released when the task ends
        // …serve the connection…
    });
}
```

Acquiring *before* `accept()` is the part worth pausing on. Excess peers then wait in the kernel's accept backlog, where they cost a socket and nothing of ours — no task, no buffer. Accept first and you've already paid for the connection before deciding you didn't want it.

`let _permit = permit;` inside the task is doing real work despite looking like a no-op. Rust drops a value at the end of the scope that owns it, and dropping a semaphore permit returns it. Moving the permit into the task is what ties "this connection is finished" to "this slot is free" — no release call to forget, no error path that skips it. This is RAII, the same pattern as a `MutexGuard`: the type's `Drop` impl *is* the cleanup, so the compiler's scope rules enforce what a human would otherwise have to remember.

Naming it `_permit` rather than `_` matters too. A bare `_` doesn't bind, so the permit would drop immediately at the top of the task and the cap would silently do nothing — a bug that only shows up under load, which is exactly when you'd rather not be debugging. The test for this leaks a permit on purpose and asserts the *second* connection is never served.

## Certificates that expire on purpose

A certificate that lasts forever is a key that's compromised forever. So node certificates expire, and a node has to renew its own before that happens, without dropping connections and without anybody logging in to help. That turned out to be four problems stacked on top of each other.

**Time.** Our first issuer converted both ends of the validity window to calendar dates. Issue a 90-second certificate at lunchtime and both ends become midnight: it's expired before it's used. Issuance now captures one instant and adds the lifetime with checked arithmetic, letting the `time` crate handle the calendar. Then the fix was too exact. A joining node whose clock ran one second behind the issuer's saw a certificate that wasn't valid *yet*, refused it, and asked again. Nobody's clocks agree to the second, so every issuer now backdates the start:

```rust
/// How far every issued certificate's `not_before` is backdated, so a signer
/// and verifier whose clocks disagree by a few minutes still accept a
/// freshly issued certificate.
pub const CLOCK_SKEW_BACKDATE: Duration = Duration::from_secs(300);
```

A Rust `const` is a compile-time value with no fixed address, closer to a typed C `#define` than to a global variable, so any module can use it for free. The lifetime still counts from the issuing instant, so a 90-second certificate stays usable for 90 seconds. Verification stays exact; only the start of the signed window moved. Issuers also judge themselves at the real issuing instant and cap every leaf at their own expiry, so an intermediate that expires in a minute can't hand out a year-long leaf.

**Swapping credentials under running listeners.** A `rustls::ServerConfig` built with yesterday's key keeps yesterday's key. Rebuilding every listener on renewal would drop connections. Instead, Bun loads one `LiveNodeIdentity`, a handle around a Tokio `watch` channel holding the current certificate and key, and clones it into the API and registry listeners, the Raft and reporting transports and its internal HTTPS clients. rustls asks a *resolver* for credentials on every handshake, and `LiveNodeIdentity` is one:

```rust
impl rustls::server::ResolvesServerCert for LiveNodeIdentity {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let current = self.current.borrow();
        let now = std::time::SystemTime::now();
        (current.identity.not_before <= now && now < current.identity.not_after)
            .then(|| Arc::clone(&current.key))
    }
}

impl rustls::client::ResolvesClientCert for LiveNodeIdentity {
    fn resolve(&self, _: &[&[u8]], _: &[rustls::SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        // None would silently become anonymous client auth on the optional-mTLS
        // API. Present the configured identity even after expiry so the peer
        // refuses it, just as with rustls's static client certificate resolver.
        Some(Arc::clone(&self.current.borrow().key))
    }
}
```

`impl Trait for Type` is how Rust attaches an interface to a type. Unlike Go, you say so explicitly, and here we implement a trait from someone else's crate (rustls) for our own type, which is how libraries let you plug in behaviour. `bool::then` turns `true` into `Some(value)` and `false` into `None`, running the closure only when needed. `Arc::clone` copies a pointer and bumps a reference count; the private key bytes never move. The two resolvers deliberately disagree about expiry. A server can refuse to present an expired leaf. A client returning `None` means "send no certificate", and our API accepts certificate-less clients (browsers, `relish`) because they authenticate with tokens. An expired *node* must not quietly become one of those, so the client side keeps presenting the old certificate and lets the peer refuse it. Session resumption is off everywhere, because a resumed TLS session skips the resolver and would keep yesterday's identity alive.

The test for this behaviour was a flake for a while ([#1841](https://github.com/reliaburger/reliaburger/issues/1841)). It signed a client certificate valid for the next five seconds, ran one good handshake, slept six seconds and expected the second handshake to be refused. On a loaded machine the setup before the first handshake (key generation, writing the identity to disk with fsyncs, building the TLS configs) could take longer than the window, and the *first* handshake failed instead. A test with a real clock and a short window is a race against its own setup. `replace` won't publish a certificate that has already expired, so an integration test can't simply start with one. The test now lives in the module, `an_expired_identity_is_presented_so_optional_mtls_refuses_it` in `src/sesame/credentials.rs`, where it can see the private `watch` sender and publish an identity that expired an hour ago directly. It has no window and no sleep. If the client resolver ever starts returning `None` for an expired certificate, the server sees an anonymous client and the test fails.

Replacement writes the new snapshot to disk first and publishes it to the `watch` channel second. It requires the same node ID, the same trust anchors and a newer serial, and a failed save leaves the live identity alone.

**Who is asking?** `POST /v1/cluster/renew` needs the internal service token *and* the client certificate from the TLS connection itself. The service token proves the request came from cluster automation; it doesn't say which node sent it, so trusting a node name in the request body would let one compromised node renew itself as any other. The leader reads the caller's current leaf (Bun puts it in a typed Axum extension after the handshake, where no header can reach it), checks the chain and revocation list again because a long-lived connection can outlive a revocation, and signs a CSR that must name the same node. As with joining, only the CSR's public key reaches the new certificate. Followers refuse rather than forward, since forwarding would present the follower's certificate and change who's asking.

**The connection that never hung up.** The resolver trick has a blind spot, and the 0.1.4 soak found it. A resolver runs at the handshake, and only at the handshake. Pickle forwards registry writes to the leader through a pooled `reqwest` connection, about one request a second, so that connection never sat idle long enough to close. Node 1 renewed its hour-long leaf at 15:38 and kept presenting the old one on that socket. At 16:11 the old leaf expired. The leader checks the caller's certificate on every proposal (that's the revocation check above), so it answered 403 to every one, about 130 of them in three minutes, and image pushes came back 503. Renewal had worked perfectly. The new leaf just never got a chance to be sent.

We could have rebuilt every pooled client on renewal, but `reqwest::Client` gets cloned into dozens of places, and missing one would bring the bug back quietly. The server is the one place every peer connection passes through, and it already retires connections after an hour. Now it also retires one when the certificate its client presented expires:

```rust
pub fn tls_connection_lifetime(peer_certificate: Option<&[u8]>, now: SystemTime) -> Duration {
    let Some(certificate_der) = peer_certificate else {
        return MAX_TLS_CONNECTION_LIFETIME;
    };
    let Ok((_, leaf)) = x509_parser::parse_x509_certificate(certificate_der) else {
        return Duration::ZERO;
    };
    let expires = u64::try_from(leaf.validity().not_after.timestamp())
        .ok()
        .and_then(|seconds| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds)));
    let Some(expires) = expires else {
        return Duration::ZERO;
    };
    expires
        .duration_since(now)
        .unwrap_or(Duration::ZERO)
        .min(MAX_TLS_CONNECTION_LIFETIME)
}
```

A client with no certificate (a browser, `relish`) keeps the full hour. Anything the parser can't read gets zero, because a certificate we can't date is one we can't trust. `u64::try_from` refuses a negative timestamp instead of wrapping it the way a C cast would, and `checked_add` returns `None` rather than panicking if the date doesn't fit in a `SystemTime`. `duration_since` returns an error when `now` is already past expiry, which `unwrap_or` turns into zero. Draining then starts 30 seconds before the limit, or halfway through a lifetime shorter than a minute, so in-flight requests finish and the client opens a fresh connection with whatever leaf is current. Renewal happens at mid-life, so in practice that's always the new one.

The regression test, `a_connection_opened_before_renewal_never_presents_the_expired_leaf`, does what Pickle did. It issues a four-second leaf, sends one request, renews to a new serial, then keeps a pooled client busy every 200 milliseconds until the old leaf has expired. The server echoes the serial it saw, and any request sent after expiry must see the new one. Before the fix, the first request after expiry still came back with the old serial.

**Who notices it's broken?** A renewal loop runs inside each Bun. Once the current leaf is past the middle of its life, it generates a fresh key locally, asks whoever is leader right now, and retries every five seconds on any failure while the old identity keeps working. An expired identity gets no bypass: the operator re-enrols the node. The loop reports its progress through another `watch` channel, and the reading side has a neat trick:

```rust
pub fn state(&self) -> RenewalState {
    if self.0.has_changed().is_err() {
        RenewalState::Stopped
    } else {
        *self.0.borrow()
    }
}
```

`has_changed()` returns an error once the sending half has been dropped. If the renewal task exits or panics, Rust drops its sender, and diagnostics report `Stopped` even though the last value it wrote said `Valid`. A dead background task can't keep claiming it's healthy, and nobody had to remember to write a final status.

The ingress proxy's certificates for your domains follow the same rules with shorter loops. Their serials are 20 random bytes with the top bits fixed (`(serial[0] & 0x3f) | 0x40` keeps the six low bits and sets the next, giving a positive number of full length), because a per-process counter gave two ingress nodes restarting on the same CA identical serials. The handshake sends the leaf *and* its intermediate, since a client that trusts only the root can't connect the two otherwise; a unit test proved the signature correct, and a real client still said `UnknownIssuer`. Cached leaves renew at mid-life, operator-supplied files hot-reload only once the certificate and key match, and API, registry and ingress TLS connections get a one-hour maximum lifetime (shorter when the client's own certificate expires sooner, as Pickle taught us above), so even a WebSocket eventually reconnects to the current certificate.

**How do you test a six-month timer?** A node leaf lives a year and renews at six months. Our unit tests fake the clock by signing certificates whose windows are already half over, but that doesn't tell you what happens to a real cluster when renewal collides with a leader election, a SIGKILL or a power cut. For that we run a multi-day soak, and a soak that renews each node zero times proves nothing. So there's exactly one knob, and it's deliberately awkward to reach:

```toml
[testing]
safety_class = "development"

[security]
leaf_lifetime_override_secs = 3600
```

It shortens the node leaf and the cluster-issued ingress leaf, and nothing else: workload identity already lives an hour, and the CAs stay put. `NodeConfig::validate` refuses it unless the node declares itself a development cluster (a missing `[testing]` section is `unknown`, which counts as protected), and only accepts 600 seconds up to the 90-day ingress default. Why so strict? A cluster of hour-long leaves turns any leader outage longer than half an hour into every node's identity expiring, and an expired identity needs an operator to re-enrol it. That's a fine thing to provoke in a soak and a terrible thing to find in production because someone copied a config file.

The interesting question is *whose* value counts. The member that signs decides: the leader for renewals, whoever handles a join, and each node for its own ingress leaves. But what if you add the setting to a running cluster, where every node already holds a leaf that won't be due for six months? Or the leader didn't get the new config and keeps handing out year-long leaves? The renewal worker treats its own override as a ceiling on how long it waits:

```rust
let lifetime = self.lifetime_ceiling.map_or(signed, |ceiling| {
    signed.min(ceiling.saturating_add(super::ca::CLOCK_SKEW_BACKDATE))
});
```

`lifetime_ceiling` is an `Option<Duration>`. `map_or(default, f)` returns `default` for `None` and `f(value)` for `Some(value)`, so the common case (no override) keeps the signed lifetime untouched. The closure receives the unwrapped value. `saturating_add` clamps at the largest representable `Duration` instead of overflowing; C would silently wrap, and `Duration`'s plain `+` would panic. The ceiling gets the 300-second backdate added because every issued leaf's window includes it; without that, a perfectly normal hour-long leaf would look "too long" and renew early. The midpoint is then taken over whichever window is shorter. A node holding a year-long leaf renews about 27 minutes after it was issued, and a node whose leader ignores the override renews once per half-hour instead of on every one-second tick. We had a test prove that second part, because the obvious version ("renew now if the leaf is longer than the ceiling") would hammer the leader with a serial allocation every second for as long as the configs disagreed.

The test for the override's own midpoint, `worker_renews_a_short_override_leaf_at_its_midpoint`, had a flake of its own ([#2008](https://github.com/reliaburger/reliaburger/issues/2008)). It installed a leaf whose midpoint was 3 s away, slept a second, and asserted that the worker hadn't renewed yet. On a Mac Studio running ten builds the setup alone used up the margin, so the renewal came on time and the test called it early. A 3 s pause before the worker starts reproduces it every time. The fix doesn't widen a guess. The test now reads the midpoint from the leaf as signed (X.509 keeps whole seconds, so it isn't exactly where the test asked), moves it 8 s out, and watches the worker right up to it. Each sample reads the call count first and the clock second. The worker reads its own clock before the leader counts the call, so a call counted before a clock reading that's still short of the midpoint is a real early renewal, and only those samples are checked. A slow host shortens the watch; it can't fake a failure. Watching all the way to the midpoint also makes the test stricter than before: a worker that renews 2 s early now fails it every time, where the old one-second look would have missed it.

## Gossip HMAC

Gossip uses UDP, which can't do TLS. Instead, we authenticate gossip messages with HMAC-SHA256. The HMAC key is derived from the cluster master secret (which members hold, but outsiders don't). Deriving it from the public Root CA certificate would prove nothing. This proves the sender holds cluster key material without the overhead of TLS on every UDP datagram.

```rust
pub fn derive_gossip_key(master_secret: &[u8; 32]) -> hmac::Key {
    let salt = Salt::new(HKDF_SHA256, b"reliaburger-gossip-hmac-v1");
    let prk = salt.extract(master_secret);
    // ... derive 256-bit HMAC key
}
```

## API authentication

Every HTTP request to the Bun API now requires a Bearer token:

```
Authorization: Bearer rbrg_a7f3b9c2e1d4...
```

Tokens have three roles:
- **Admin** — full access (deploy, stop, create tokens, manage secrets)
- **Deployer** — deploy and stop apps, view status
- **ReadOnly** — view status, logs, and service resolution

Only a hash of each token goes into Raft, never the token itself. Since 0.2.1 that hash is plain SHA-256 of the whole token string, and "Token validation" below explains why it isn't the password hash we started with:

```rust
pub(crate) fn hash_secret(plaintext: &str) -> Result<Vec<u8>, TokenError> {
    if !looks_like_token(plaintext) {
        return Err(TokenError::WeakSecret);
    }
    Ok(digest(plaintext).to_vec())
}
```

The middleware skips authentication for `/v1/health` (so liveness probes still work) and when no user tokens exist yet. That second case is a bootstrap window, not permission to publish an open control plane: Bun only permits it on an IP-literal loopback listener. Wildcard, routable and hostname listeners are refused until the cluster has a real user token.

### A scoped token stays scoped

Tokens can also be scoped to an app or a namespace, and a scope is only worth something if nothing lets you step outside it. An audit found several side doors.

An administrator scoped to namespace `team` could create an *unscoped* administrator token, discarding the boundary with one API call. Token management, join tokens, secret rotation and image signing act on the whole cluster, so there's no app or namespace to check them against; they now need an unscoped administrator. The same goes for overriding someone else's test lease.

The apply handler checked a manifest's apps against the caller's scope and then passed its jobs along unchecked, so a token confined to namespace `a` could run a job in namespace `b`. Worse, the apps were committed before the jobs were looked at. Now apps and jobs feed one iterator of targets (`Iterator::chain` walks the first iterator, then the second, without copying either), and every target is checked before the first Raft write. Jobs that run host commands also need the host-exec permission. A manifest can't rewrite its own rules either: `[permission.*]` and namespace quota declarations need an unscoped administrator, otherwise `ci` could grant itself `host-exec` in the very manifest that's limited by its absence.

Finally, the check has to survive a network hop. A follower that forwards an apply to the leader passes along the *user's* token or session cookie. Swapping in the node's own service token would erase the identity whose permissions the leader needs to check. Each fix got a test that looks at Raft state and the agent's command queue, not just the HTTP status, and a positive test next to it. A permission system that refuses everything is secure and useless.

Apply and batch submission now use the same `authorize_workload` function for
these target checks. Each handler passes the authenticated caller, workload
name, effective namespace, whether `exec` or `script` requests host execution,
and its replicated permission snapshot. The function checks scope first,
`Deploy` next, and `HostExec` when needed. It returns `Result<(), Response>`;
Rust's `?` operator passes an existing refusal straight back without replacing
its status or message. Roles, lease ownership and administrator policy still
belong to their existing handlers.

A source control keeps both handlers on that path and detects a copied decision
or a missing host-exec check. A separate transport regression uses one real
scoped bearer for leader apply and follower batch requests. It checks allowed
paths as well as refusals, unchanged Raft state and an acknowledged empty
mutation queue. Its finite command actor records dispatch; actual child
execution belongs to the ProcessGrill and owned-runc suites.

### Tokens for a node with no seat

Every node reads its tokens from its own Raft replica, and that's the trouble with a node that has no seat. A node outside the council isn't a voter or a learner, so nothing replicates to it, and its replica stays empty. With `require_mtls` on, a joining node keeps its API listener closed until tokens arrive, so it waited 30 seconds, gave up, and systemd started it again, forever ([#1477](https://github.com/reliaburger/reliaburger/issues/1477)). 0.2.5 brought spare nodes in as learners up to the council cap, which fixed two, four and six nodes, but `max_council_size` is seven by default, so the eighth node of any secure cluster still hit it. And tokens were only the visible part: the same empty replica meant no revocation list and no rotated CA ever reached that node either.

We could have made every node a learner. That's a one-line change in the planner, but then every node replicates the whole log, which is the cost the council exists to avoid. Instead a node with no seat asks the leader for what it needs. The leader serves `/v1/cluster/security-view` from a linearizable read, so a deposed leader can't hand out a stale revocation list, and only to a caller presenting a current node certificate. What it sends is `SecurityState::node_view()`: the CA certificates, token hashes, the CRL and node leaf records, the wrapped age keys that decrypt the secrets of apps the node runs, and the wrapped Ingress CA key for its ingress leaves. It never sends the keys that issue identity (the root, Node and Workload CA keys, the OIDC signing key) or join tokens. The wrapped keys open only with the master key, which every node holds already.

The receiving end is the part we liked. Nothing that reads tokens, the CRL or the trust set had to change, because the council handle answers for the node:

```rust
pub async fn security_state(&self) -> SecurityState {
    let local = self.state_machine.desired_state().await.security_state;
    if local.is_initialised() {
        return local;
    }
    self.leader_security_view.read().await.clone().unwrap_or(local)
}
```

`unwrap_or(local)` returns the empty local state when no view has arrived yet, so a reader never waits here. Bun's five-second security refresh fetches the view whenever its replica holds nothing, and keeps the last one if the leader can't be reached, the way a follower that can't reach quorum keeps its replica. A token revoked on the leader stops working on the node within one refresh.

"Nothing had to change" turned out to be one thing too generous. A token's `[permission]` block (later in this chapter) doesn't live in the security state; it's desired state, applied with the manifest that declares it. So the view brought a seatless node every token and none of the blocks that narrow them, and that node treated a token limited to `ns-a` as one that could deploy and push anywhere (#2538). The registry batch found it while wiring the blocks into `docker push` (#2398). Now the view carries the blocks too, and the council handle answers for them the way it answers for tokens:

```rust
pub async fn permissions(&self) -> BTreeMap<String, PermissionSpec> {
    if !self.holds_security_state().await
        && let Some(view) = self.leader_security_view.read().await.as_ref()
    {
        return view.permissions.clone();
    }
    self.state_machine
        .read_desired(|state| state.permissions.clone())
        .await
}
```

That's a let-chain (chapter 7) guarding a lock: the read guard lives only as long as the `if`, so the early `return` clones the map out before the lock is let go. It falls back to the replica when no view has arrived, not to an empty map, because a seated node that has never had a token still has its blocks there. The test, `a_node_without_a_seat_enforces_the_leaders_permission_blocks`, fetches a real view from the leader's endpoint, hands it to a node with no seat, and drives that node's own API and registry with a real bearer token: `apply` into `ns-b` and a push to `ns-b/app` both get 403, and a push to `ns-a/app` gets past the gate. Before the fix the apply got as far as looking for a leader, and the push as far as committing.

The weak link was "the leader". A node with no seat has no Raft metrics, so it learns who leads from the gossip leader hint, and the first version sent its service token to whatever address that hint named, over TLS that accepted any node certificate. Every node holds the gossip key, so one compromised worker could name itself leader and hand every seatless node its own tokens and CA (#2406). Now `SecurityViewClient::fetch` takes the node id the hint names along with its address. It refuses before connecting unless that node is a voter of the council this node knows, its own membership or, with no seat, the expected council `relish join` saved (Chapter 2, "Council membership check"), and the TLS connection is bound to that node id, so a voter's name with an impostor's address fails the handshake. `leader_api_target` returns the pair, and `leader_api_address` is now a one-line wrapper around it for callers that only need the address.

### Evaluating a policy isn't enforcing it

Roles and scopes are blunt. A `[permission]` block sharpens them: it names a token and lists what that token may do, and to which apps.

```toml
[permission.ci]
actions = ["deploy"]
apps = ["web"]
```

`PermissionSpec::allows(action, app, namespace)` answers the question correctly, and its unit tests prove it. The trouble was who asked. Only the deploy, scale, exec and host-exec handlers called it. The log, metric and admin handlers checked role and scope and stopped there, so `ci` above could deploy nothing but `web`, yet it could still read every app's logs and metrics. Even `actions = []` didn't take those reads away. A release review caught it (B18), and the lesson is worth more than the fix: a test that says `allows` returns `false` proves nothing about a handler that never calls it.

So the route matrix in `src/bun/authz.rs`, which already recorded the role every route needs, grew a third column: the action a spec must grant.

```rust
pub enum PermissionGate {
    App(PermissionAction),      // on the {app} the path names
    Body(PermissionAction),     // on each app the request body names
    Cluster(PermissionAction),  // on every app, in every namespace
    Filtered(PermissionAction), // answer, minus what isn't granted
}

gated(Get, "/v1/logs/{app}/{namespace}", AnyToken, App(LOGS)),
gated(Get, "/v1/logs/sql", AnyToken, Cluster(LOGS)),
gated(Get, "/v1/top", AnyToken, Filtered(METRICS)),
```

Each variant of a Rust `enum` can carry data, here the action. `gated` is a `const fn`: a function the compiler can run at compile time, which is what lets the matrix stay a plain `const` array rather than something built at startup.

`Cluster` is the interesting one. Raw log SQL, the metric store and token management name no app, so there's nothing to check a per-app grant against. The only grant that covers them is one for every app in every namespace, and `allows_cluster_wide` says exactly that. Admin routes are `Cluster(ADMIN)`, so a spec on an Admin token that leaves out `admin` quietly takes away token management and upgrades. That's a sharp edge, and the manual says so.

`Filtered` covers routes that shouldn't fail outright. `relish top` with a grant for `api` shows `api`'s rows. The dashboard renders without its alert panel, and an app page renders without charts that would only have drawn 403s.

Two tests keep it honest. The cheap one reads the source: for every gated row, the handler's body must mention `PermissionAction::Logs` (or whichever action). The expensive one sends real requests. It walks every refusing row in the matrix and plays each caller against it: every role with no spec, a grant for the action, for `admin`, for another app, for another namespace, a spec with `deploy` only, an empty one, a browser session, a scoped token, the system principal and the bootstrap window. A refusal must be a 403, and an allowed caller must never get one. A router layer injects each caller's identity, so hundreds of requests don't each pay for an Argon2 hash. One more test drives the review's first failing rows through the real middleware, with a real bearer token and a real session cookie.

Two things stay deliberately ungated. Nodes fan out log and metric reads to each other as the system principal, and no spec can name it, so `relish logs` still hears from every node; the node you asked filters the merged answer for you. And `secret-read` gates nothing, because no API route returns a decrypted secret: the agent decrypts `ENC[...]` straight into the instance's environment. We documented that rather than invent a route for it to guard.

## Secret encryption

Application secrets shouldn't live in plaintext in your git repository. Reliaburger uses `age` for asymmetric encryption. You encrypt secrets with the cluster's public key, and only the cluster can decrypt them.

In your app config:
```toml
[env]
DATABASE_URL = "ENC[AGE:YWdlLWVuY3J5cH...]"
```

You don't need the cluster's key files on your laptop to encrypt a value. `GET /v1/secret/public-key` returns the active public recipient and its generation to any authenticated caller, including read-only ones. A public recipient can encrypt but can't decrypt, so the endpoint returns a two-field `SecretPublicKey` struct rather than serialising the stored keypair, which also holds wrapped private material. `relish secret pubkey` is a thin wrapper around that request. It used to read only the bootstrap file `relish init` leaves behind, which a quickstart user never sees and which goes stale after a rotation, so the CLI now asks the cluster by default and keeps the file as the offline option (`relish secret pubkey cluster/`).

The encrypting half is `relish secret encrypt`, and it used to take the plaintext as a positional argument and nothing else. An argument is about the worst place for a secret: on Linux any local user can read `/proc/<pid>/cmdline` while the command runs, the shell writes it to history, and CI systems echo commands into their logs (#2407). It now reads the value from `--value-file`, or from standard input when no value is given, and at a terminal it asks with echo off, reusing the `prompt_secret` that `relish ca backup` already had. One trailing newline is dropped (`strip_suffix("\r\n").or_else(|| value.strip_suffix('\n'))`), so `echo value | relish secret encrypt ...` seals `value` and not `value\n`. clap's `conflicts_with = "value"` refuses a file and an argument together before our code runs. The argument form stays for values that aren't secret, and its `--help` says what it exposes.

At container startup, Bun decrypts `ENC[AGE:...]` values and injects the plaintext as environment variables. The decrypted value never touches disk — it goes straight from memory into the container's process environment.

Namespaces can have their own `age` keypairs, so team A's secrets can't be decrypted by team B's workloads.

## Raft log encryption at rest

The Raft log contains almost everything: wrapped CA keys, API token hashes, scheduling state, app configs. Even with key wrapping, we want another layer of protection for the log itself.

Every Raft entry is encrypted with AES-256-GCM before it's written to disk. Each entry's key is derived with HKDF from the cluster master key and a fresh random salt:

```rust
const RAFT_LOG_HKDF_INFO: &str = "reliaburger-raft-log-encryption-v1";

pub fn derive_log_encryption_key(
    master_key: &[u8],
    salt: &[u8; 32],
) -> Result<[u8; 32], RaftEncryptionError> {
    Ok(crypto::hkdf_derive_key(
        master_key,
        salt,
        RAFT_LOG_HKDF_INFO,
    )?)
}
```

The `?` converts a `CryptoError` into a `RaftEncryptionError` on the way out, through the `From` impl that `#[from]` generates. The fresh salt means identical entries produce different ciphertext.

Be clear about what this buys. The master key lives on the node, in `master.key`, because every node needs it to unwrap CA keys and authenticate gossip. So the encryption protects a stolen disk, a copied `log.redb` or a careless backup of the data directory. It doesn't protect against someone with root on a running node: they can read the master key as easily as Bun can. And it only covers log entries. The Raft snapshot, `snapshot.redb`, which holds token hashes, wrapped keys and the whole desired state, is written in plaintext, and so are Raft's vote and log-position records. A cluster started without a master key writes a plaintext log too.

We decided to say exactly that rather than extend the encryption now. The snapshot would need the same key, which sits on the same host, so encrypting it with the master key would add work without changing who can read it. The real fix is a key the host's root account can't simply read, sealed to a TPM or derived from the node's hardware identity, and that's planned ([#1775](https://github.com/reliaburger/reliaburger/issues/1775)).

## eBPF firewall wiring

Phase 3 gave us the eBPF `connect()` hook and the `firewall_map` BPF hash map. Phase 4 populates it.

When you deploy an app with `firewall.allow_from`:

```toml
[app.db.firewall]
allow_from = ["api", "frontend/web"]
```

Bun resolves `"frontend/web"` to that app's cgroup IDs and writes allow rules to the BPF map. The eBPF connect hook consults this map when a caller from one namespace reaches a destination in another. If the source cgroup has no grant for the destination app, the connection is denied with `EPERM`.

Apps in the same namespace always reach each other, with or without `allow_from`; that's namespace isolation without any configuration. An earlier draft of the whitepaper promised `allow_from` would also narrow callers *inside* a namespace. The code never did, and in the 0.2.0 audit we chose to drop the promise rather than half-build it (decision D4). `allow_from` opens cross-namespace paths, nothing more. Finer control would reuse the real-address map from Chapter 3, so it may come back later.

Two things turned this from "advertised" into "on by default". First, `relish init` now writes `[ebpf]` and `[dns]` enabled when it runs as root on Linux with `runc` installed, and Bun refuses to start a rootful runc node whose eBPF data path fails to load. Before, the generated config had eBPF off, so a cluster built the documented way enforced nothing and said nothing. Second, a node that *can't* enforce isolation (rootless runc, ProcessGrill, macOS) refuses `allow_from` at deploy, the same way it refuses an egress allowlist, and `relish wtf` warns when a cluster with more than one namespace has such a node. A grant that opens a path through a wall that isn't there would be worse than useless: it would tell you the wall exists.

## The perimeter firewall

The eBPF firewall polices app-to-app traffic. The *perimeter* firewall polices the host itself: it keeps the outside world away from ports that only cluster members have any business touching — the gossip/Raft/reporting ports (9443–9445), the management API (9117), and the container host-port range. It's plain nftables, no eBPF, and it's reconciled straight from gossip membership. Every known cluster node gets a blanket `accept`; those ports are `drop`ped for everyone else. Policy stays `accept`, so SSH and whatever else you run on the box is untouched.

```
table ip reliaburger {
  chain input {
    type filter hook input priority 0; policy accept;
    iif "lo" accept
    ip saddr { 10.0.1.1, 10.0.1.2 } accept   # cluster members
    tcp dport 9443 drop
    tcp dport 9444 drop
    tcp dport 9117 drop
    # ...
  }
}
```

That ruleset looks obvious. It took two genuinely nasty bugs to get right, and both are worth your time because they'll bite you in any firewall you ever write.

**Always accept loopback first.** The first version had no `iif "lo" accept`. Everything worked in tests. Then on a real node, every `relish` command hung — `relish nodes`, `relish council`, the lot. No error, just a hang. The reason: `relish` talks to the local agent on `127.0.0.1:9117`, and the `tcp dport 9117 drop` rule doesn't care that the packet came from loopback. The source address is `127.0.0.1`, which isn't a cluster member, so the SYN was dropped on the floor. No RST, no refusal, just silence — which is exactly what a dropped packet looks like from the other end. The fix is one line, and it's the first rule in every sane firewall: accept loopback before you drop anything.

**`nft -f` appends; it doesn't replace.** We reconcile the firewall every time gossip membership changes. The first cut just fed the table definition to `nft -f` each time — and discovered the hard way that feeding `table ip reliaburger { ... }` to `nft -f` *adds* those rules to the existing chain rather than replacing them. So each reconcile stacked another full copy. That would be harmless, except the very first copy was generated at boot, before gossip had found anyone, when the only "member" was the node itself. Its `drop` rules sat at the front of the chain and shadowed the later copy that actually allowed the peers. Result: a node that gossiped happily but refused every peer's Raft connection. The fix is to make the ruleset idempotent — ensure the table exists, delete it, then recreate it, all in one atomic transaction:

```
table ip reliaburger {}
delete table ip reliaburger
table ip reliaburger { chain input { ... } }
```

Now every reconcile leaves exactly one clean copy, no matter how many times it runs.

## Under the hood: the crypto primitives

The security layer rests on a handful of cryptographic building blocks. Let's walk through them, because understanding what they do (and what they don't do) matters when you're trusting them with your cluster's secrets.

### HKDF: one secret, many keys

HKDF (HMAC-based Key Derivation Function) is how we turn a single master secret into multiple purpose-specific keys without any of them being related to each other. Two phases: extract (compress the input into a pseudorandom key), then expand (stretch it into the output you need).

```rust
pub fn hkdf_derive_key(ikm: &[u8], salt: &[u8; 32], info: &str) -> Result<[u8; 32], CryptoError> {
    let salt = Salt::new(HKDF_SHA256, salt);
    let prk = salt.extract(ikm);

    let info_bytes = [info.as_bytes()];
    let okm = prk
        .expand(&info_bytes, HkdfLen)
        .map_err(|_| CryptoError::HkdfFailed)?;

    let mut key = [0u8; 32];
    okm.fill(&mut key).map_err(|_| CryptoError::HkdfFailed)?;
    Ok(key)
}
```

The `info` parameter is the magic. Derive a key with `"reliaburger-node-ca-wrap-v1"` and another with `"reliaburger-raft-log-encryption-v1"` from the same master secret and same salt, and you get two completely unrelated 256-bit keys. Even if an attacker recovers one derived key, they learn nothing about the other. The `ring` crate enforces this by requiring a custom type implementing `KeyType` for the output length — another example of Rust's type system preventing mistakes.

### AES-256-GCM: encrypt and authenticate

AES-GCM gives us both confidentiality (the ciphertext is gibberish without the key) and authenticity (any tampering is detected). The `ring` crate expresses this through a two-step API:

```rust
pub fn aes_256_gcm_encrypt(
    key: &[u8; 32],
    plaintext: &[u8],
) -> Result<(Vec<u8>, [u8; 12]), CryptoError> {
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes).map_err(|_| CryptoError::RngFailed)?;

    let unbound_key = UnboundKey::new(&AES_256_GCM, key)
        .map_err(|_| CryptoError::EncryptionFailed)?;
    let sealing_key = LessSafeKey::new(unbound_key);

    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut in_out = plaintext.to_vec();
    sealing_key
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
        .map_err(|_| CryptoError::EncryptionFailed)?;

    Ok((in_out, nonce_bytes))
}
```

Three things worth noticing. First, we generate a fresh random nonce for every encryption. Reusing a nonce with the same key is catastrophic for GCM — it reveals the XOR of two plaintexts. `ring` can't enforce uniqueness at the type level (it would need to track every nonce ever used), but the type is called `Nonce::assume_unique_for_key` to make you think about it.

Second, `seal_in_place_append_tag` modifies the buffer in place — the plaintext becomes ciphertext, and a 16-byte authentication tag is appended. No separate allocation for the ciphertext. This is an optimisation, but it also means the plaintext is gone. You can't accidentally leak it after encryption.

Third, `LessSafeKey` can't be cloned, serialised, or sent across threads. You create it, use it, and it disappears when the function returns. The type system prevents you from accidentally persisting the encryption key alongside the ciphertext.

### Token validation: the wrong hash for the job

Phase 4 stored tokens the way you'd store passwords: Argon2id with a random salt per token. It felt like the responsible choice. Argon2id is slow and memory-hungry on purpose, so an attacker who steals the hashes can't try billions of guesses a second on a GPU.

Now think about what those guesses are. A password hash protects *short, human-chosen* secrets. `hunter2` and `Summer2026!` are in every cracking dictionary, so making each guess cost 20 ms really does stop an attacker. Our tokens aren't chosen by humans. Each one is `rbrg_` plus 32 bytes from the operating system's random number generator: 256 bits. Even at a trillion guesses a second, you'd expect to need around 10^57 years to find one. Making each guess slower doesn't change "never" into anything. The salt is pointless for the same reason: it defends against precomputed tables of likely passwords, and there are no likely 256-bit secrets.

So the slowness bought nothing, but every request paid for it. Bun checks the bearer on every API call, against every stored token in turn, and nothing cached the answer. With ten tokens in the store one request cost 177 ms of hashing, and each Argon2 verification briefly allocated about 19 MiB. Chapter 10 had to bound that work with a semaphore and push it onto a blocking thread pool. Then in the 0.2.0 soak the API node, answering thousands of job-controller requests an hour, ran out of memory during an upgrade (#892): glibc's allocator keeps part of the freed memory resident, and 19 MiB at a time adds up.

In 0.2.1 we switched to SHA-256 (#912). Validation hashes the bearer once and compares the digest with each stored one:

```rust
pub fn validate_token_at(
    plaintext: &str,
    stored: &ApiToken,
    now: SystemTime,
) -> Result<MatchedSecret, TokenError> {
    validate_digest_at(&digest(plaintext), stored, now)
}

fn digests_equal(candidate: &[u8; 32], stored: &[u8]) -> bool {
    super::ca::constant_time_eq(candidate, stored)
}
```

`digest` returns `[u8; 32]`, a fixed-size array whose length is part of its type, so the compiler knows every candidate is exactly 32 bytes. The stored side is a `&[u8]` slice, because it comes out of Raft as a `Vec<u8>`. `constant_time_eq` is the comparison join tokens already used: it XORs every byte pair into one accumulator instead of stopping at the first difference, so the time it takes doesn't reveal how much of the digest a guess got right. Strictly, learning the digest wouldn't help an attacker (SHA-256 can't be run backwards), but the constant-time compare costs nothing, so we keep the defence. The same measurement as before now takes under 7 µs, and a burst of verifications on four threads no longer moves peak memory at all.

The fast hash is safe only while every secret behind it is long and random, so the code says so twice. `hash_secret` refuses anything that isn't `rbrg_` plus 64 hex characters, and the byte count is pinned at compile time:

```rust
pub const TOKEN_SECRET_BYTES: usize = 32;

const _: () = assert!(TOKEN_SECRET_BYTES >= 32);
```

`const _: () = ...` declares an unnamed constant, and evaluating a constant happens at compile time, so a failing `assert!` here is a build error, not a runtime panic. Someone who "simplifies" tokens to 8 bytes gets told off by the compiler before a single weak token exists.

The stored format changed, so 0.2.1 starts a fresh cluster and everyone reissues their tokens. Before 1.0 we don't migrate (see `src/compatibility.rs`).

What would we do differently? Ask what kind of secret we're protecting before picking the hash. "Hash passwords with Argon2" is good advice, and these weren't passwords.

### The CA hierarchy generation

The full hierarchy is built in one function, showing how each CA chains to the root:

```rust
pub fn generate_ca_hierarchy(
    cluster_name: &str,
    wrapping_ikm: &[u8],
) -> Result<CaHierarchy, CaError> {
    let root = generate_root_ca(cluster_name, SerialNumber(1))?;

    let node = generate_intermediate_ca(
        CaRole::Node, cluster_name, SerialNumber(2),
        SerialNumber(1),  // parent = root
        &root.signing_keypair, &root.certificate_params,
        wrapping_ikm,
    )?;

    let workload = generate_intermediate_ca(
        CaRole::Workload, cluster_name, SerialNumber(3),
        SerialNumber(1),  // parent = root
        &root.signing_keypair, &root.certificate_params,
        wrapping_ikm,
    )?;

    let ingress = generate_intermediate_ca(
        CaRole::Ingress, cluster_name, SerialNumber(4),
        SerialNumber(1),  // parent = root
        &root.signing_keypair, &root.certificate_params,
        wrapping_ikm,
    )?;

    Ok(CaHierarchy { root, node, workload, ingress })
}
```

All three intermediates sign directly from the root with `BasicConstraints::Constrained(0)`, meaning they can sign end-entity certificates but can't create further sub-CAs. This prevents hierarchy abuse — a compromised Node CA can forge node certificates, but it can't create a rogue Workload CA.

The root keypair is available during this function (we need it to sign the intermediates) but it's not stored anywhere persistent. After `generate_ca_hierarchy` returns, the caller seals the root key with `age` and then drops it from memory. From that point on, the root key only exists encrypted on disk.

## The keys nobody was holding

Here's an uncomfortable thing we found much later, reviewing our own work. Every primitive in this chapter was implemented, tested, and correct. And almost none of it did anything at runtime.

The reason was mundane. All the CA operations, the OIDC signing, the secret decryption at container startup, need one input: the 32-byte master secret, the `wrapping_ikm`. `relish init` generated it and wrote it to `{cluster}-master.key`. The running agent? It hardcoded `wrapping_ikm: None` with a `// TODO` next to it. So `sign_workload_csr` reached the line where it unwraps the CA key, found `None`, and bailed out with "no wrapping IKM available". The crypto was a beautifully built engine with no fuel line.

Two symptoms followed from the same root. The bootstrap `SecurityState` — the CAs, the age keypair, the OIDC config — was never loaded into Raft either, so `/v1/identity/jwks` returned 503 and `relish token list` had nothing to list. And the dev cluster handed out no key material at all, so there was nothing to load even if we'd wired the loading.

Fixing it is not glamorous, which is exactly why it's worth showing. First, a config section pointing the node at its secrets:

```rust
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecuritySection {
    pub master_key_path: Option<PathBuf>,
    pub bootstrap_path: Option<PathBuf>,
}
```

Both fields are `Option<PathBuf>`. A node with neither set still boots — that's the single-node case, no cluster, no PKI. A node with `master_key_path` set loads the key or dies trying. That "or dies trying" matters. A node told to load security material and then quietly booting *without* it is the worst outcome: it looks secure and isn't. So the loader fails closed, and it fails closed on file permissions too:

```rust
let mode = meta.permissions().mode();
// Any group (0o070) or other (0o007) permission bit set is too open.
if mode & 0o077 != 0 {
    return Err(BootstrapError::PermissionsTooOpen { path: path.to_path_buf(), mode: mode & 0o777 });
}
```

A master key that the whole box can read is a leaked master key. We refuse to load one.

The `Option` then flows all the way through. `cluster_params_from_config` turns the two paths into an `Option<[u8; 32]>` and an `Option<Box<SecurityState>>`, and both ride into the runtime on the `ClusterParams` struct. On a genuinely fresh bootstrap — no seeds, and the durable Raft store from Chapter 2 reports itself empty — the node seeds the `SecurityState` into Raft exactly once:

```rust
if params.seeds.is_empty() && store_fresh {
    let mut members = BTreeMap::new();
    members.insert(raft_id, self_info.clone());
    let _ = council.initialize(members).await;

    if let Some(state) = &params.bootstrap_security_state
        && let Err(e) = seed_bootstrap_state(&council, state).await
    {
        eprintln!("cluster: failed to seed security bootstrap state: {e}");
    }
}
```

Notice we lean on the durable store to make this idempotent. We don't track "have I seeded yet?" in a flag. A restarted node has a populated store, `store_fresh` is false, and the whole block is skipped. The `let Some(...) && let Err(...)` is Rust's `let`-chain: bind the state if it's there, run the seed, and only take the branch if it failed. From Raft, the state replicates to every node that joins, so only the bootstrap node ever needs the bootstrap file. The joiners get the master key (to unwrap their own operations) and read the rest out of consensus.

The lesson is one every distributed system eventually teaches. "Implemented and tested" is not "working". A unit test proves a function does what it says when you call it with the right arguments. It says nothing about whether anything ever calls it with the right arguments. The wiring is the system.

## The middleware nobody attached

Loading the keys made the crypto *work*. It didn't make anything *enforced*. We had an `auth_middleware` — a proper axum layer that reads a Bearer token, validates the Argon2 hash, checks the role. We had tokens that now persisted in Raft. And the two were never introduced to each other. The router was built without the layer. `relish` sent no `Authorization` header. You could create a token, admire it, and then watch every unauthenticated request sail straight through.

Turning it on sounds like one line: `.layer(auth_middleware)`. It wasn't, for three reasons worth walking through, because each is a design decision the naive version gets wrong.

**When is the door locked?** The middleware already had a rule: if no tokens exist, allow everything. That reads like a bug ("fails open!") but it's the right default for a system you bootstrap yourself. A brand-new cluster has no tokens, and you need *some* way to create the first one. So the door is open until you create a token, and locks the moment you do. We kept that, but tightened it: the check keys on *user* tokens, not on the store being non-empty, because of the second problem.

**Who authenticates the cluster to itself?** When you ask node A for logs that live partly on node B, A calls B's API. Turn on auth and that internal call gets a 401 — the cluster locks itself out. A needs a credential B will accept. We didn't want to store one (a stored token would make the store non-empty and slam the bootstrap door shut before you'd made a single real token). So the service token is *derived*, not stored:

```rust
pub fn derive_service_token(ikm: &[u8; 32]) -> Result<String, TokenError> {
    let bytes = crypto::hkdf_derive_key(ikm, &SERVICE_TOKEN_SALT, "reliaburger-service-token-v1")?;
    Ok(format!("rbrg_{}", hex::encode(bytes)))
}
```

Every node runs this over the same master key (Stage 3a put it on every node) and gets the same string. The middleware is handed that string and accepts it as a `__system` principal, in constant time, alongside the stored-token check. So the cluster authenticates to itself with a shared secret nobody had to distribute — it falls out of the key they already share. And because it's never in the token store, it doesn't count as a "user token", so the bootstrap door stays open until *you* create the first real one.

**How does the lock notice a new key?** We seeded the middleware's token store once, at startup. But tokens are created at runtime, on the leader, into Raft. A store loaded once at boot never sees them — you'd create a token and enforcement would never engage until a restart. So a small task re-reads the tokens from Raft every few seconds:

```rust
tokio::spawn(async move {
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = refresh_shutdown.cancelled() => break,
            _ = ticker.tick() => refresh_token_store(&refresh_store, &refresh_council).await,
        }
    }
});
```

The `select!` is the idiom for "do this on a timer, but drop everything the moment we're told to shut down": whichever branch's future finishes first wins, and a cancelled `CancellationToken` resolves immediately. The five-second lag between creating a token and it being enforced is real, and deliberate — a poll is far simpler than threading a change-notification out of the Raft state machine, and five seconds is nothing for an operation you do by hand. That last part stopped being true once agents arrived. An agent's token is created and used within the same second, and Chapter 10's "Every node at once" threads the notification out after all.

Three problems, none of them the crypto. Attaching a middleware is trivial; deciding what happens during bootstrap, how the system talks to itself once locked, and how the lock learns about new keys is the actual work. Same lesson as before, one layer up: the wiring is the system.

## Signing the whispers

The API is behind a lock now. Gossip isn't. Every node shouts SWIM datagrams over UDP — "are you alive?", "I think node-3 is dead" — and anyone on the network can shout back a lie. A forged datagram claiming a healthy node is dead is a denial-of-service with no packets dropped. UDP can't do TLS, so we sign each datagram with an HMAC.

The nice part is we don't need to distribute anything. The gossip key is derived from the master secret every node already loaded in Stage 3a:

```rust
pub fn derive_gossip_key(ikm: &[u8; 32]) -> hmac::Key { /* HKDF over the master key */ }
```

Same master key on every node, same derived key, no key exchange. (The original code derived it from the root CA *certificate* — but a certificate is public, so that authenticated nothing. The master key is the secret; use the secret.)

Signing happens in the transport, not in the forty-odd places that build a message. The `GossipMessage` already had a `hmac: [u8; 32]` field sitting zeroed "until Phase 4". The trick is what you sign over: the message *with that field zeroed*, so sender and receiver compute identical bytes.

```rust
pub fn canonical_bytes(&self) -> Result<Vec<u8>, postcard::Error> {
    let mut canonical = self.clone();
    canonical.hmac = [0u8; 32];   // sign over the message minus the signature slot
    postcard::to_stdvec(&canonical)
}
```

This carries a quiet load-bearing assumption: postcard has to produce the *same* bytes on both nodes. It does, but only because the payload is `Vec`s and scalars. The day someone adds a `HashMap` to a gossip message, its iteration order will differ per process, the bytes will differ, and every node will silently reject every other node's gossip — a cluster that dissolves for no visible reason. So `canonical_bytes` carries a comment that says, in effect: *if you put a map here, make it a `BTreeMap`.* The send path signs; the receive path drops anything that doesn't verify, reusing the exact `continue` that already skipped malformed datagrams. A node with the wrong master key now simply doesn't exist as far as its peers are concerned.

One honest caveat we wrote down rather than hid: during a rolling upgrade, a node that's learned to verify will drop gossip from a peer that hasn't yet learned to sign (it's still sending zeroes). Because signing and verifying ship in the same binary and the key was already on every node, a coordinated restart converges in seconds. If we ever needed zero-downtime upgrades, we'd add an "accept unsigned during the transition" flag. We didn't need it, so we didn't build it — but we said so.

## Verifying the ingredients

The last gap: image signatures. We had a `verify_signature` that chains a signature to the cluster CA, and a config flag `require_signatures`. And in between, a check that only asked *is there a signature?* — never *is it valid?* A forged signature blob passed.

The awkward discovery was that there was nowhere to call the real verifier. The function that would live in a scheduler — read desired state, place replicas, check the image — doesn't exist yet; central scheduling is a later chapter. The only place an image actually becomes a running container today is the agent's local deploy loop. So that's where the gate goes:

```rust
for (app_name, spec) in &config.app {
    if let Err(reason) = self.enforce_image_signature(spec).await {
        let _ = events.send(ApplyEvent::Error { message: reason }).await;
        continue;   // refuse this app; the others still deploy
    }
    // ...deploy...
}
```

`enforce_image_signature` reaches the root CA the same way secret decryption already did (through the council), looks the image up in the replicated manifest catalogue, and — for a Pickle-hosted image — verifies the signature against that CA. External-registry images (nginx from Docker Hub) aren't ours to vouch for, so they pass. A local image with no signature, or a tampered one, is refused. This is deliberately *local* enforcement: each node vouches for what it runs, which is exactly the right guarantee until a central scheduler exists to vouch cluster-wide.

One more thing had to travel with the root CA to make this honest: the CRL. Chaining a signature to the cluster CA proves the signer *was* trusted when the certificate was issued, not that it still is. If a signing key leaks and you revoke its certificate, images it signed before the revocation must stop deploying. So `enforce_image_signature` passes the council's CRL alongside the root CA, and the keyless verifier checks the leaf and every intermediate against it before it even looks at the signature bytes. A revoked certificate anywhere in the chain fails the deploy closed. Revocation that doesn't reach every trust decision isn't revocation; it's a suggestion.

Checking every link turned out to need one more question per link: is the issuer allowed to issue at all? `validate_chain_at` checked that each certificate was signed by the next one and named it as issuer, and that all were in date. It never asked whether that next one was a CA ([#2409](https://github.com/reliaburger/reliaburger/issues/2409)). A workload holds its own identity leaf's private key, so it can sign a certificate of its own, with the code-signing usage and any signer identity it likes, naming its leaf as issuer. The chain `[forged, workload leaf, Workload CA]` then validated up to the root. Only a node can attach a keyless signature today, so nothing outside could use this yet, but it's exactly the kind of gap that opens the day a less privileged path to submit a signature arrives. The walk now calls `check_is_issuing_ca` on every certificate that acts as an issuer: it must say `CA:TRUE`, allow `keyCertSign` if it states a key usage at all, and have a path length that allows the CA certificates below it. Our intermediates carry path length 0, so they may sign only leaves. The leaf itself must not be a CA. The TLS verifiers never had this gap, because webpki enforces all of RFC 5280's path rules; we kept the hand-written walk here because swapping in webpki would mean re-proving the build signer's longer validity rules against it. `verify_keyless_rejects_a_leaf_issued_by_another_leaf` builds the forged chain with rcgen and `validate_chain_at_rejects_a_non_ca_issuer` checks the walk directly, with the honest tail of the same chain still passing.

Two different domains — gossip integrity and registry trust — one theme. The primitive was always there; the enforcement point was the missing piece.

## What Rust taught us

Phase 4 is where Rust's ownership model really earns its keep. Cryptographic key material is the poster child for "use after free" and "double use" bugs. In C, you'd need to manually track which functions own which keys and when to zero them. In Rust, ownership rules enforce this automatically.

When we clone a CA's wrapped key for unwrapping, the original stays untouched in the Raft state. When we derive an HKDF key and use it for encryption, the derived key is dropped as soon as the function returns. No dangling references, no use-after-free.

The `ring` crate makes this even stricter. An `aead::LessSafeKey` can't be cloned or serialised. You create it, use it, and it's gone. The type system prevents you from accidentally persisting encryption keys to disk.

## Tests

Cryptography is a dream to unit-test and a nightmare to test any other way. The functions are pure: same input, same output, every time. HKDF is deterministic, AES-GCM round-trips, a tampered ciphertext always fails the tag check. None of it needs a network, a second node, or root. So Phase 4 is almost entirely unit-tested, with the tests living next to the code in `src/sesame/`.

### What the unit tests prove

The roster maps directly onto the primitives in this chapter:

- **CA hierarchy** — generation and chain validation: a node cert verifies against the Node CA, which verifies against the Root, and a Workload-CA-signed cert does *not* validate as a node cert.
- **Key identifiers** — every intermediate and leaf carries an authority key identifier equal to its issuer's subject key identifier, including issuers rebuilt from stored DER and rotated intermediates.
- **HKDF** — determinism (same `ikm`/salt/info gives the same key) and separation (different `info` gives unrelated keys).
- **AES-256-GCM** — encrypt/decrypt round-trips, and the one that matters most: flip a byte of ciphertext and decryption returns an error, never plaintext.
- **Key wrapping** — wrap an intermediate CA key, unwrap it, get the original back; unwrap with the wrong purpose string and it fails.
- **`age` secrets** — encrypt/decrypt, plus namespace isolation (team B's key can't read team A's secret).
- **Token hashing** — the stored hash is the SHA-256 of the full token; a correct, wrong, revoked or wrong-length token does what you'd expect; a secret without 256 random bits is refused at issue time; a property test changes one character of a real token at every position and checks it never validates; and the three roles (`Admin`/`Deployer`/`ReadOnly`) gate the right operations.
- **Gossip HMAC**, **mTLS config building**, **Raft log entry encryption**, **eBPF firewall rule resolution** — each gets its own test.

A nice property of testing crypto this way: the tamper-detection and namespace-isolation tests are *negative* tests. They assert that the wrong key fails. Those are the tests that actually tell you the security property holds, not just that the happy path works.

### Running them

No gating here. Crypto needs nothing but a CPU, so the whole chapter runs under a plain:

```sh
cargo test --lib sesame
```

The one thing the unit tests *don't* cover is the full token-and-revocation lifecycle across a running cluster — single-use enforcement in the agent, secret rotation windows, certificate revocation lists. That needs `SecurityState` in Raft, so its integration test (`tests/suite/security_integration.rs`, labelled "Phase 10") arrives with Chapter 10. It drives the `sesame` library directly — no running agent — so it too runs under a plain `cargo test`.

### Private files need private temporary files too

Writing a credential to `context.tmp`, changing its permissions, and renaming it
sounds atomic. It still has two problems. The temporary file can be readable
before the permission change, and a pre-existing symlink at that predictable
name can redirect the write into another file.

The shared identity writer now uses `tempfile::Builder` to create a unique file
with the requested mode before writing any bytes. It syncs the contents,
atomically replaces the destination, and syncs the containing directory. The
`NamedTempFile` owns cleanup on errors; a successful `persist` transfers ownership
to the destination path. This also makes managed-cluster checkpoints durable.

A regression test plants a temporary symlink beside a context and verifies that
saving the context leaves the other file untouched. The original implementation
failed this test. The identity suite checks that certificate persistence still
works with the safer writer.

### Let a new node reach the enrolment endpoint

Real VM qualification found a circular dependency in the perimeter firewall.
Only gossip members could reach the management and cluster ports. A new node
needed those ports to enrol and become a member. Loopback integration tests,
which deliberately disable the host firewall, couldn't expose that problem.

`security.bootstrap_peers` lists explicit IP addresses that may reach those
ports before membership exists. It grants network reachability, not a cluster
identity: the join endpoint still requires its node-bound token, and internal
transports still enforce their configured authentication. These rules don't
permit traffic to container host ports. Quickstart knows the addresses of its
owned VMs before it configures any node, so it supplies that exact list.

The field uses Rust's `IpAddr` type rather than strings or raw nftables fragments.
Serde rejects malformed addresses while parsing configuration. Rule rendering
separates IPv4 and IPv6 and retains the final drop rules for outsiders. We also
pass the actual configured listener ports into the perimeter instead of assuming
the default ports. Tests assert both the narrow accept rules and the remaining
drops; the managed VM test exercises the enrolment path with the firewall active.


A real VM also caught a less obvious firewall mistake. Linux chose an ephemeral
client port inside our protected container-port range for a registry download.
The reply came back to that port and our input chain dropped it. We now accept
connection-tracked replies before applying the destination-port restrictions.
We deliberately match `ct direction reply`, not every established connection:
an inbound connection must still obey the current peer policy after membership
changes. Both IPv4 and IPv6 tables use the same ordering.

### Let the operator in, and only to the API

The first people to run Reliaburger on their own Linux boxes hit the perimeter
from the other side. They set up three nodes, minted an admin token, pointed
`relish` on their laptop at `https://192.168.0.101:9117` and got... nothing. A
hang, then a timeout. The laptop isn't a cluster member and isn't a bootstrap
peer, so its SYN met `tcp dport 9117 drop`. The guide's workaround was an SSH
tunnel into Node 1's loopback, which works but is a strange thing to require
for talking to your own cluster.

The rule generator had supported an allowlist for the management port since
Chapter 3. Nothing in `node.toml` fed it. So the fix is mostly plumbing, plus a
decision about what the allowlist may open:

```toml
[security]
operator_cidrs = ["192.168.0.0/24", "10.1.2.3/32", "2001:db8:1::/48"]
```

It lives in `[security]` next to `bootstrap_peers`, the other perimeter
allowlist, and it opens exactly one port: the API. Gossip, Raft and reporting
stay members-only, because no human needs to speak those protocols. The Pickle
registry port isn't in the perimeter's drop list at all (it has its own TLS and
auth), so there's nothing to open there. The rendered rule is as narrow as it
reads:

```
ip saddr { 192.168.0.0/24, 10.1.2.3/32 } tcp dport 9117 accept
```

Why `operator_cidrs` and not `bootstrap_peers`? A bootstrap peer is a machine
that's about to become a node, so it gets the cluster ports too. An operator's
laptop never will. Two lists with two meanings beat one list with a comment
saying "careful what you put here".

This only changes who can *reach* the port. Every request still needs a token,
and with `require_mtls` the transport is still TLS against the cluster CA.

Validation runs at config load, in `NodeConfig::validate`, rather than when the
firewall reconciles. The reconcile path treats a bad CIDR as a warning and
keeps the old ruleset, which is right for a running node but a terrible way to
tell someone they made a typo: they'd just stay locked out. Two values are
refused on top of plain syntax errors. A `/0` admits the whole internet, which
is never what "let my laptop in" means, and there's no override flag, because
the fix is always to list the networks you actually use. And a CIDR with host
bits set, like `192.168.0.17/24`, is an error that names the network you
probably meant:

```rust
fn mask_to_prefix(address: IpAddr, prefix_len: u8) -> IpAddr {
    match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix_len)).unwrap_or(0);
            IpAddr::V4((u32::from(v4) & mask).into())
        }
        // ...the same for IPv6 with u128
    }
}
```

`u32::from(v4)` turns an `Ipv4Addr` into its 32-bit integer (the `From` trait
is Rust's standard conversion interface), and `.into()` goes back the other
way; the compiler works out the target type from the `IpAddr::V4(...)` around
it. `checked_shl` is a shift that returns `None` instead of misbehaving when
you shift by the full width. In C, `x << 32` on a 32-bit integer is undefined
behaviour; in Rust a plain `<<` by 32 panics in debug builds. We refuse `/0`
before we ever get here, but `unwrap_or(0)` keeps the function total anyway.

There's no hot reload of `node.toml`, so "the config reload path" is a restart:
Bun reads the list at startup, `configure_perimeter` hands it to the agent and
clears the cached membership set, and the first reconcile renders it. Every
later reconcile (on a membership change) re-renders from the same config, so
the operator rule survives nodes coming and going. A unit test pins the
rendered text; a privileged test in `tests/owned_network.rs` applies the real
ruleset inside a throwaway network namespace and connects from two addresses,
proving the operator reaches 9117 but not 9443, and that an outsider on the same
subnet reaches neither.

An enrolled node can join gossip before Raft has replicated its API tokens.
Refusing its public listener immediately caused a restart loop which delayed
replication further. Bun now waits up to thirty seconds for the token refresh
before opening that listener. Timeout still fails closed. Tests deliver a token
after startup begins and separately check the empty-store deadline. A shutdown
guard cancels already spawned tasks when startup exits with an error; Rust drops
the guard on both the success and error return paths.



A renewal test needs two clocks. The real certificate must remain valid long
enough for TLS to complete, while the connection lifetime calculation can use
an injected time close to expiry. We use the ordinary TLS listener and pooled
client, allow a request to lose its connection during retirement, and require
the next successful connection to present the renewed certificate. A handler
records old-identity requests after the test deadline even if no response reaches
the client. Keeping retirement disabled in a negative control proves the test
would catch the original bug. Production still uses the current system time.

The route permission guardian follows the same shared workload rule. It parses
the actual helper and credits Deploy only when that permission is checked
unconditionally and its error is propagated. A handler must call the exact
shared helper and return its refusal. Conditional host-execution permission
does not satisfy an unconditional route gate. Source controls catch missing
wiring; the paired HTTP tests still exercise the actual token and refusal.
