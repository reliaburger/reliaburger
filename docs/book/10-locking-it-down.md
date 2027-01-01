# Locking It Down

Phase 4 gave us the cryptographic foundation: a four-tier CA hierarchy, mTLS between nodes, API tokens stored only as hashes, secret encryption with age, and Raft log encryption at rest. That's solid infrastructure. But there's a piece missing that any serious distributed system needs: workload identity.

When your API server calls your database, how does the database know it's really the API server? When your payment processor talks to an external cloud service, how does it prove who it is? In Kubernetes, you'd reach for ServiceAccounts, IRSA, or Workload Identity Federation. We're going to build the equivalent from scratch.

## Workload identity

Every workload in Reliaburger gets its own cryptographic identity. Not a shared secret, not a static password, but a proper X.509 certificate with a SPIFFE URI that says exactly what the workload is. Plus an OIDC JWT token for talking to cloud providers.

The design is zero-configuration. Deploy an app, it gets an identity. No annotations, no sidecar injectors, no admission webhooks.

That's the design. Today only app instances (and image builds) are issued one, and only on a cluster: a standalone node has no council to sign it. Job tasks don't get an identity yet, though the URI below already has room for them.

### SPIFFE URIs

SPIFFE (Secure Production Identity Framework for Everyone) gives us a standard way to name workloads. A SPIFFE URI looks like this:

```
spiffe://prod/ns/default/app/api
```

The trust domain is your cluster name. Then namespace, workload type (app or job), and name. Simple, hierarchical, unambiguous. Two workloads with different URIs are different identities. Same URI means same identity.

That last sentence only holds if Bun actually carries the cluster name into the agent. For a while it didn't: node certificates and CA names used the value passed to `relish init`, but workload issuance quietly wrote `default`. `[cluster].name` now stores the identity in every generated node config. Bun validates it once, passes it into the agent as immutable state, and uses the same value for certificate SANs, OIDC claims and persistent build signers. A `payments.prod` cluster therefore issues `spiffe://payments.prod/...`, not an identity that accidentally belongs to some imaginary default cluster.

We already defined the `SpiffeUri` type back in Phase 4:

```rust
pub struct SpiffeUri {
    pub trust_domain: String,
    pub namespace: String,
    pub workload_type: WorkloadType,
    pub name: String,
}

impl SpiffeUri {
    pub fn to_uri(&self) -> String {
        let kind = match self.workload_type {
            WorkloadType::App => "app",
            WorkloadType::Job => "job",
        };
        format!(
            "spiffe://{}/ns/{}/{}/{}",
            self.trust_domain, self.namespace, kind, self.name
        )
    }
}
```

### The CSR model

Here's the key insight: the private key never leaves the worker node. The worker generates a keypair, sends a Certificate Signing Request (CSR) to the council, and the council signs it with the Workload CA. The CSR contains the public key and the SPIFFE URI, but not the private key.

This is the same model that HTTPS certificate authorities use. You generate a key on your server, send a CSR, and get back a signed certificate. The CA never sees your private key.

```rust
pub fn create_workload_csr(
    spiffe_uri: &SpiffeUri,
) -> Result<(Vec<u8>, Vec<u8>), IdentityError> {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| IdentityError::KeyGenFailed(e.to_string()))?;
    let private_key_der = key_pair.serialize_der();

    let uri_string = spiffe_uri.to_uri();

    let mut params = CertificateParams::default();
    // CN = SPIFFE URI
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, &uri_string);
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;

    // The SPIFFE URI goes in the Subject Alternative Name as a URI type
    let uri_san: SanType = SanType::URI(uri_string.try_into()?);
    params.subject_alt_names = vec![uri_san];

    let csr = params.serialize_request(&key_pair)?;
    Ok((csr.der().to_vec(), private_key_der))
}
```

Two things to notice about the Rust here.

First, `rcgen::SanType::URI`. X.509 certificates have a field called Subject Alternative Name (SAN) that can hold DNS names, email addresses, IP addresses, or URIs. SPIFFE uses URI SANs. The `rcgen` crate's `SanType` enum has a variant for each of these, and `SanType::URI` produces the correct ASN.1 tag (tag 6 in the GeneralName CHOICE, per RFC 5280). We don't need to handle ASN.1 encoding manually.

Second, the function returns `(csr_der, private_key_der)` as two separate byte vectors. The CSR goes over the wire. The private key stays put. Rust's ownership model makes this separation explicit in the type system. You can't accidentally send the private key because it's a separate `Vec<u8>` that you'd have to deliberately move.

### Council-side validation

When the council receives a CSR, it doesn't just blindly sign it. It validates:

1. The CSR's URI SAN matches the workload the council expects (based on the scheduler's placement decisions)
2. The requesting node is actually supposed to be running this workload

Our first version of the signer got this subtly, dangerously wrong. It checked that the expected URI SAN was *present* in the CSR, then handed the whole CSR to `signed_by()` — which signs the SAN list exactly as the requester submitted it. Spot the problem? A compromised node could send a CSR containing the expected URI *plus* another workload's SPIFFE URI, or a DNS name like `payments.internal`, and the council would cheerfully sign all of them. The presence check passes; the smuggled names ride along.

The fix is a rule worth framing: **never sign what the requester asked for — sign what the server decided.** The only thing the signer takes from the CSR is its public key. Everything else, the SAN list above all, gets rebuilt server-side from the identity the council expects:

```rust
pub fn validate_and_sign_csr(
    csr_der: &[u8],
    expected_spiffe_uri: &SpiffeUri,
    serial: SerialNumber,
    workload_ca_keypair: &KeyPair,
    workload_ca_params: &CertificateParams,
    now: SystemTime,
) -> Result<Vec<u8>, IdentityError> {
    let csr_params = CertificateSigningRequestParams::from_der(&csr_der_ref)?;

    // The CSR must claim the identity the council expects. This is a
    // request check only — the claimed SAN list is never signed as-is.
    let has_matching_uri = csr_params.params.subject_alt_names.iter().any(|san| {
        matches!(san, SanType::URI(uri) if uri.as_str() == expected_uri)
    });
    if !has_matching_uri {
        return Err(IdentityError::CsrValidationFailed(...));
    }

    // Rebuild the certificate contents server-side.
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::URI(expected_uri.try_into()?)];
    // ... DN, key usages, serial ...
    params.not_before = time::OffsetDateTime::from(now - CLOCK_SKEW_BACKDATE);
    params.not_after = time::OffsetDateTime::from(now + WORKLOAD_CERT_LIFETIME);

    let issuer = Issuer::from_params(workload_ca_params, workload_ca_keypair);
    let signed = params.signed_by(&csr_params.public_key, &issuer)?;
    Ok(signed.der().to_vec())
}
```

The `rcgen` crate gives us the CSR round-trip. We enabled the `x509-parser` feature on rcgen to get `CertificateSigningRequestParams::from_der()`, which parses the incoming CSR and extracts the public key and SANs. `signed_by(public_key, issuer)` on `CertificateParams` is the key move: it builds a certificate from *our* parameters around *their* public key. The `Issuer` borrows the CA's params and keypair: its name and key identifier go into the leaf, its key signs it. (rcgen 0.13 took the issuer as a certificate plus a key, so we used to self-sign a throwaway copy of the CA just to hand it over. 0.14 dropped that dance.) The worker still has the only copy of the private key, the council has the CA key, and neither side ever sees the other's.

The regression test (`smuggled_csr_sans_are_not_signed`) hand-builds a hostile CSR with two extra SANs, signs it, parses the issued DER, and asserts the SAN set contains exactly one URI — the expected one.

### Certificates expire fast (and exactly)

Workload certificates live for 1 hour. That's deliberate. Short-lived certificates mean that if a credential is stolen, the window for misuse is tiny. Compare this with Kubernetes ServiceAccount tokens, which historically had no expiry at all.

There was a second bug hiding in that sentence, though. The original signer converted `now` and `now + 1 hour` to *calendar dates* with a hand-rolled days-since-epoch helper, because that's the shape `rcgen::date_time_ymd()` wants. A certificate issued at 14:00 got `not_before` and `not_after` both equal to that day's midnight — a "one-hour" certificate that was either valid for the rest of the day or already expired, depending on which side of midnight the maths fell. The fix was to stop converting at all: rcgen's validity fields are `time::OffsetDateTime` values, and the `time` crate implements `From<SystemTime>`, so `time::OffsetDateTime::from(now + WORKLOAD_CERT_LIFETIME)` gives second-precision timestamps directly. The hand-rolled date helpers went in the bin, which is the best kind of fix.

Two details worth copying. The signer takes `now` as a parameter instead of calling `SystemTime::now()` inside — an injected clock, so the test can pin a fixed instant and assert the exact window (`one_hour_certificate_window_is_exact_not_calendar_dates`). And `not_before` is backdated by five minutes (`CLOCK_SKEW_BACKDATE`), because the verifying node's clock rarely agrees with the signer's to the second, and a freshly issued certificate that's "not yet valid" is a miserable bug to chase.

Rotation happens at the 30-minute mark (half the lifetime). The worker generates a fresh keypair, sends a new CSR, gets a new certificate. The old one is replaced atomically on the tmpfs mount. The workload doesn't need to do anything.

```rust
pub enum RotationState {
    Valid,           // Fresh, no action needed
    NeedsRotation,   // 30 min passed, time to re-CSR
    GracePeriod,     // Council unreachable, extended validity
    Expired,         // Hard expired, workload must stop
}
```

If the council is unreachable when rotation is due, the worker keeps the certificate it has and tries again on each check. Nothing extends it, though. The design sketched a 4-hour local grace period, five hours in all, and `GracePeriod` above is the state it would use, but nothing in Bun's renewal loop ever enters it. It couldn't help much anyway: a certificate's `notAfter` is signed, and the peer checks it, not the worker. So a council outage breaks workload mTLS between 30 and 60 minutes in, one hour after each instance's last good rotation. The design doc said otherwise in the present tense until the November 2026 audit caught it (#2498); an operator who planned a three-hour council window around "five hours" would have found out the hard way.

### OIDC JWTs

X.509 certificates are great for mTLS between services. But when your workload needs to talk to AWS, GCP, or Azure, you need an OIDC token. Cloud providers support Workload Identity Federation: "I'll trust tokens signed by your OIDC issuer."

We generate an Ed25519 signing keypair during `relish init` and store it (wrapped) alongside the CA hierarchy. When a workload gets its certificate, it also gets a JWT signed with this key.

```rust
pub fn mint_jwt(
    claims: &WorkloadJwtClaims,
    config: &OidcSigningConfig,
    wrapping_ikm: &[u8],
) -> Result<String, OidcError> {
    let pkcs8_bytes = crypto::unwrap_key(wrapping_ikm, &config.signing_key_wrapped)?;
    let key_pair = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes)?;

    let header = json!({"alg": "EdDSA", "typ": "JWT", "kid": config.key_id});
    let header_b64 = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
    let claims_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_string(claims)?.as_bytes());

    let signing_input = format!("{header_b64}.{claims_b64}");
    let sig = key_pair.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());

    Ok(format!("{signing_input}.{sig_b64}"))
}
```

We didn't add a JWT crate for this. JWT is three base64url segments joined by dots. We already have `ring` for Ed25519 signing and `base64` for encoding. About 30 lines of code instead of another dependency.

The JWT claims include the SPIFFE URI as the subject, the cluster name, namespace, node, and instance ID. External verifiers use the JWKS endpoint (which publishes the Ed25519 public key in RFC 8037 OKP format) to validate these tokens.

### Rotating the signing key

For a long time that one key was forever: no command replaced it, though the incident runbook told operators to "rotate the OIDC signing keypair" ([#709](https://github.com/reliaburger/reliaburger/issues/709)). A rotation has one awkward property. Every running workload holds a token the old key signed, valid for up to an hour, and an outside verifier, a cloud provider say, caches the JWKS. Swap the key outright and both break at once.

So the old key doesn't go away. It retires. `SecurityState` keeps a list of retiring keys beside the active one, each with a `not_after`, and the verifier picks a key by the token's `kid`:

```rust
let Some(key) = keys.iter().find(|key| key.key_id == kid) else {
    return Err(OidcError::UnexpectedKeyId { got: kid.to_string(), want: /* the accepted kids */ });
};
let claims = verify_signature_and_decode(token, &key.public_key_der)?;
```

The order of those two lines matters. An unknown `kid` is refused before anything checks a signature, which is the same reason the algorithm is checked first: a token shouldn't get to choose what it's verified against. `relish identity rotate-signing-key` makes the new key on the leader, and Raft carries it to every replica. The leader makes it, not the state machine, because applying a log entry has to give the same answer on every node, and "generate a random key" doesn't. JWKS lists both keys during the window: 75 minutes, the token's hour plus clock skew plus ten minutes of slack. An hourly sweep then retires the old key.

One piece of Rust is worth pausing on. The auth middleware's `verify` is a plain synchronous function, and each node now refreshes its verifier's keys every five seconds from council state. A `std::sync::Mutex` would work, but the project's rule keeps those out of shared state. A `tokio::sync::Mutex` can't be locked from synchronous code. So the keys live in a `watch` channel: `borrow()` is synchronous and cheap, and the refresher's `send_if_modified` replaces the set only when it really changed.

### Only the leader signs

Signing a workload certificate reads the CA from linearised state and takes a serial number from Raft, so it only works on the leader. For most of the project every node called its own council to sign, and every follower got an error back. The error went into a progress message, the container started anyway, and its `/run/reliaburger/identity/` stayed empty. The V02 soak's identity app ran on all three nodes for 76 minutes and only the leader's copy ever had a certificate.

Followers now forward the CSR (never the key) to `POST /v1/cluster/workload-csr` on the leader, over the node's mTLS connection. The leader identifies the asking node by its certificate, derives the SPIFFE identity from the instance id rather than trusting the caller, and refuses an app that isn't scheduled on that node. A node can't talk the leader into a certificate for someone else's workload.

### Identity delivery

The workload sees its identity at `/run/reliaburger/identity/`:

```
/run/reliaburger/identity/
    cert.pem      — the workload's X.509 certificate
    key.pem       — the private key (never left this node, owner-only)
    ca.pem        — Workload CA + Root CA chain
    bundle.pem    — cert + CA chain concatenated
    token         — OIDC JWT (owner-only)
    api-token     — the same JWT for the Reliaburger API alone (owner-only)
    meta.json     — rotation metadata (no secrets)
```

This is a bind mount from the host into the container. The OCI spec adds it automatically:

```rust
let identity_host_dir = crate::sesame::identity::instance_identity_dir(
    &volumes_dir, instance_id,
);
mounts.push(OciMount {
    destination: PathBuf::from("/run/reliaburger/identity"),
    source: Some(identity_host_dir),
    mount_type: Some("bind".to_string()),
    options: vec!["bind".to_string(), "ro".to_string()],
});
```

The directory starts empty. Files appear after the CSR round-trip completes. On rotation, files are updated atomically (write to `.tmp`, rename). A workload that needs mTLS should watch for `cert.pem` to appear, then reload on change.

For process workloads (ProcessGrill), there's no container to mount into. Instead, the `RELIABURGER_IDENTITY_DIR` environment variable points to the host path.

### One directory per instance, cradle to grave

The host side of that mount deserves its own story, because the first version got the granularity wrong. Identity files landed in `{volumes}/.identity/{namespace}/{app}` — one directory per *app*. Run two replicas of `web` and they share the directory; each CSR round-trip overwrites the other replica's private key and JWT. A rolling redeploy dropped the in-memory rotation entry with the old instance, and an adopted workload came back with `identity: None`, so its certificate silently ran out. Key material also survived `relish stop`, sitting on disk with nothing attached to it.

The fix is one idea applied at every point in the lifecycle: **the identity directory belongs to the instance, not the app.** `{volumes}/.identity/{instance_id}`, created before the container, destroyed with it.

- **Before create.** The agent prepares the directory at the same pre-start seam where it programs egress: the bind-mount source must exist before `runc create`, and this is where the backing mount goes. On Linux, running as root, the directory is a dedicated size-bounded tmpfs (`mode=0700`), so private keys never touch persistent storage. On macOS or rootless it's a plain `0700` directory — a documented gap, same honesty rule as the network chapter's non-runc runtimes.
- **After start.** The CSR round-trip writes the files. The key and token are `0600`, and under root they're chowned to the container's runtime UID (65534) so the workload — not just root — can read its own owner-only key. A `meta.json` sidecar records the SPIFFE URI and the rotation schedule; it holds no secrets.
- **On stop, redeploy, rollback.** The directory (and its tmpfs) goes with the instance. A rolling redeploy provisions the new instance's identity, then removes the retired instance's directory; a failed redeploy removes the half-born instance's directory during rollback.
- **On adoption.** When a new `bun` process adopts workloads from a previous one (a crash restart, a self-upgrade), it rebuilds each `WorkloadIdentity` from the per-instance directory — the PEM files plus `meta.json`. The adopted workload keeps its certificate *and its rotation schedule*: the next rotation fires when the pre-restart one would have, not thirty minutes after whenever the process happened to restart. Rotation state lives on disk, not in process memory. Directories with no live owner (instances that died while `bun` was down) get swept at the same moment.

That last point is the general lesson. Any timer you keep only in memory is a timer that resets on restart, and for credentials "resets" means "quietly never fires" (identity was `None`; nothing rotates `None`). If a schedule matters across restarts, it has to be derivable from disk.

### When the leader can't sign yet

Only the leader signs, and leaders come and go. In December 2026 the 0.3.6 eight-hour rehearsal walked every node through an upgrade and back. One node came back, re-created three replicas, and asked the leader for three certificates while the leader was still restarting. All three CSRs failed with a connection error. Two of the apps didn't care: they came up healthy without a certificate, and the rotation tick fetched one a little later. The third was the soak's mTLS app, and it stayed `failed`, with zero restarts and its app one replica short, for the next 45 minutes ([#2756](https://github.com/reliaburger/reliaburger/issues/2756)). Only killing Bun on that node cleared it: `Failed` lived in the agent's memory, and nothing in a running agent ever looked at it again.

The mTLS app does what the previous section recommends: it waits for `cert.pem` to appear before it does anything else, including opening its health port. So its probe was refused, again and again, while it waited. The rotation tick does retry a missing identity every 30 seconds, but it only did so for instances in `Running`, and this one was still in `HealthWait`, waiting for a first healthy probe it could never pass. Nothing asked the leader again. After 60 refused probes the startup grace from Chapter 1 ran out. That grace assumes a probe that never passes is a wrong path or port, which fails the same way every time, so the node stopped the instance and marked it `Failed` for good. Here the probe was fine. The certificate was missing.

Two changes close the loop, one for each half. First, the rotation tick retries a missing identity for every started instance, `HealthWait` and `Unhealthy` as well as `Running` (and, since #3005 below, `Starting`). The states it retries live in one small function with an exhaustive `match`, so a new `ContainerState` variant won't compile until someone decides whether it needs a certificate:

```rust
fn awaits_identity(state: ContainerState) -> bool {
    match state {
        ContainerState::Starting
        | ContainerState::HealthWait
        | ContainerState::Running
        | ContainerState::Unhealthy => true,
        ContainerState::Pending
        | ContainerState::Preparing
        | ContainerState::Initialising
        | ContainerState::Stopping
        | ContainerState::Stopped
        | ContainerState::Failed => false,
    }
}
```

`matches!` would be shorter, but it has an implicit "everything else is `false`", and that's exactly the arm that hid `Starting`.

A leader that's back within the grace now signs in time, and the app comes up without a restart. Second, for an outage that outlasts the grace, the agent checks what was missing before it gives up. When the grace runs out on an instance with no identity, on a cluster that issues them, it names a different cause, `RestartCause::IdentityMissing`, and the instance is restarted under its restart policy instead of failed. The decision carries the probe and the failures in a row, as `restart.never_healthy` does, so `relish agent explain` shows which probe was waiting:

```rust
fn awaits_workload_identity(&self, instance_id: &InstanceId) -> bool {
    let issues_identities = self
        .cluster
        .as_ref()
        .is_some_and(|cluster| cluster.council.is_some());
    issues_identities
        && self
            .supervisor
            .get_instance(instance_id)
            .is_some_and(|instance| instance.identity.is_none())
}
```

`Option::is_some_and` takes a closure and returns `true` only when the option holds a value and the closure says yes, so a node with no cluster, or an instance that's already gone, reads as `false` without a `match`. The cluster check matters. A standalone node never issues identities, so every instance there has none, and without the check a genuinely wrong probe on a laptop would restart for ever instead of failing.

A review of the fix found the gap between the two halves. Say the leader comes back at 100 seconds into a 120-second grace, and the retry lands the certificate at 118. The app sees `cert.pem`, but it takes a couple of seconds to open its port, so the last probes are still refused. The instance has its identity by then, so the restart path no longer applies, and it goes `Failed`: the very end state we set out to fix. So the first identity to land on an instance still in `HealthWait` resets its probe counters in `record_stored_identity`, and the app gets a fresh grace to come up with its certificate. `an_identity_landing_late_in_the_grace_gives_a_fresh_grace` lands the identity two probes before the limit, refuses three more, and checks the instance still waits, then passes and is `Running`.

What if the leader never comes back? Then the replica restarts once per grace, for ever, because a long-running app's restart budget is unlimited. The back-off doesn't pace it. At the default 10-second interval the grace is 600 seconds, exactly `RESTART_FORGIVEN_AFTER`, so each restart is forgiven before the next one and the back-off goes back to a second. One restart every ten minutes is gentle enough on a node, and a job stops at its `max_restarts`, as any job does.

Adding the variant made the compiler stop us again, as it did when `NeverHealthy` arrived in Chapter 1: `retry_restart` matches on the cause to name the decision it records, so we had to say what an `IdentityMissing` restart is called. It's `restart.identity_missing`, and `relish agent explain` shows it.

Two tests in `src/bun/agent/tests/` pin the fix against a "leader" that hangs up on every CSR. `missing_identity_is_retried_before_the_first_healthy_probe` deploys a health-checked app, lets its CSR fail, and checks that the next retry tick starts a new signing while the instance is still in `HealthWait`. `a_replica_never_healthy_without_its_identity_is_restarted_not_failed` refuses every probe until the grace runs out, and checks that the instance is killed and restarted once, with one `restart.identity_missing` decision, not `Failed`. Then the leader comes back: the retry tick asks again, the signature lands, the first healthy probe passes, and the replica is `Running`, all in the same agent, with no Bun restart. Its twin, `a_replica_never_healthy_with_its_identity_is_still_failed`, gives the instance a certificate first and checks that a probe that's really wrong still ends in `Failed`.

### Identity before health, on every path

A fresh instance gets its identity right after it launches, before anyone probes it. A rolling or blue-green replacement didn't. It was launched, registered, and then had to pass its deploy health check before the worker asked for its certificate. For most apps the order doesn't matter. For the mTLS app it's fatal: it waits for `cert.pem` before it listens, so the health check was refused until it timed out, the replacement was rolled back, and the next attempt did the same. The 0.4.0 gate's fast tier caught it ([#3005](https://github.com/reliaburger/reliaburger/issues/3005)). A Bun restart sent `soak-mtls-a` down the rolling path, and eleven replacements in a row failed with `ConnectionRefused` while the app ran a replica short for 28 minutes. The retry tick couldn't rescue them either, because a replacement stays `Starting` until it's healthy, and `Starting` wasn't on the list.

So `start_replacement` and the blue-green loop now call `provision_identity` straight after `register_rolling_instance`, before the health wait, as the fresh path does. A signing that fails doesn't fail the replacement: `provision_identity` returns nothing to fail with, the health check decides as before, and the rotation tick, which now covers `Starting`, asks again. The wait is bounded by `WORKLOAD_SIGNING_TIMEOUT` and comes before the health clock starts, so it doesn't eat into `health_timeout`.

`replacement_that_needs_its_certificate_to_be_healthy_is_rolled_out` runs both strategies against a real signing leader, with a health endpoint that answers 200 only once a replacement's identity directory holds `cert.pem`. Before the fix both rolled back. `missing_identity_is_retried_for_a_starting_replacement` checks that the retry tick asks for a `Starting` instance's identity.

### What we built

The crypto library layer is complete and tested:
- `src/sesame/identity.rs` — CSR creation (worker), validation + signing (council), identity bundles, per-instance delivery (tmpfs-backed on Linux root), rotation state machine
- `src/sesame/oidc.rs` — Ed25519 keypair generation, JWT minting and verification, JWKS endpoint response
- `src/sesame/types.rs` — `WorkloadIdentity`, `OidcSigningConfig`, `WorkloadJwtClaims`
- `src/sesame/init.rs` — OIDC keypair generation during cluster bootstrap

The integration hooks are in place:
- `WorkloadInstance` has `identity` and `identity_mount` fields
- OCI spec includes the `/run/reliaburger/identity/` bind mount
- `SecurityState` has `oidc_signing_config` for Raft storage

The full agent-to-council CSR flow (where the agent automatically requests and installs certificates during deploy) depends on `SecurityState` being accessible through the council, which we'll wire up alongside the "SecurityState in Raft" item later in this phase.

## Image signing

Workload identity gives every running process a certificate. Image signing answers a different question: is this container image what we think it is?

You build an image in CI, push it to Pickle, and deploy it. Between push and deploy, someone could swap the image for a compromised one (supply chain attack). Image signing prevents this. The image gets a cryptographic signature at build time. Before scheduling, the scheduler checks the signature. No signature, no deployment.

### Two signing methods

We support two approaches because different teams have different workflows.

**Keyless signing** uses the build job's workload identity. The build job already has an ECDSA P-256 keypair (from its SPIFFE certificate). After pushing the image, it signs the manifest digest with that key and attaches the certificate chain. Verification follows the chain back to the cluster's root CA. No signing keys to manage, rotate, or protect. The keypair is ephemeral -- it exists only for the lifetime of the build job.

**External key signing** is for images you build elsewhere. You (or your CI system) sign with a long-lived ECDSA P-256 key via `relish sign`. You register the public key in each node's trust policy, and the deploy gate verifies signatures against those registered keys. It's the same idea as cosign, but not cosign's format: the signed message is the digest string itself. (The first version of `relish sign` got this badly wrong; see "Whose key is it, anyway?" below.)

```rust
pub enum SigningMethod {
    Keyless { issuer: String, identity: String },
    ExternalKey { key_id: String },
}
```

### Signing with ring

The actual signature uses `ring::signature::EcdsaKeyPair` with P-256 SHA-256. The message is the manifest's digest string -- the same `sha256:abc...` string that identifies the image.

```rust
pub fn sign_manifest_digest(
    digest: &Digest,
    private_key_pkcs8: &[u8],
) -> Result<Vec<u8>, SigningError> {
    let key_pair = EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        private_key_pkcs8,
        &SystemRandom::new(),
    )?;
    let sig = key_pair.sign(&SystemRandom::new(), digest.as_str().as_bytes())?;
    Ok(sig.as_ref().to_vec())
}
```

A nice property of the design: the workload identity's ECDSA P-256 keypair (generated by `rcgen` in `create_workload_csr`) is PKCS#8 DER, which is exactly what `ring::signature::EcdsaKeyPair::from_pkcs8` expects. No format conversion needed. We verified this with a test that generates a workload CSR keypair and then signs a digest with it -- it works because both rcgen and ring use the same PKCS#8 encoding.

### Verification

For keyless signatures, verification has two steps:

1. Verify the certificate chain (leaf cert -> Workload CA -> Root CA). We reuse `sesame::cert::verify_signature()` from Phase 4.
2. Extract the public key from the leaf certificate and verify the ECDSA signature with `ring::signature::UnparsedPublicKey`.

For external key signatures, verification checks that the public key appears in the trust policy's `keys` list, then verifies the signature.

### Trust policy

Signature enforcement is opt-in via node configuration:

```toml
[images.trust_policy]
require_signatures = true
keys = ["MFkwEwYHKoZIzj0CAQ..."]  # base64-encoded ECDSA P-256 public keys
```

When `require_signatures` is `true`, Bun checks the image before every deploy (`enforce_image_signature` in `src/bun/agent/launch.rs`). The scheduler places the app regardless; the node that would run it refuses. (An earlier draft of this chapter said Meat refused to place it. `check_image_schedulable()` exists, but only its tests call it.) If the image exists in Pickle's manifest catalog without a valid signature, the deploy fails with the image named. Images from external registries (Docker Hub, GHCR) are not checked -- they're not in the catalog.

This design means pushes never fail due to missing signatures. Your CI pipeline keeps working. But unsigned images sit in Pickle, waiting. They're visible in `relish images` but unschedulable until signed. The separation is clean: the registry accepts everything; the scheduler enforces trust.

Two details of the lookup were tightened in Phase 12b (finding IMG1). First, the policy key is the canonical repository path as pushed — `team/app` matches `team/app`, not a basename-stripped `app` — so a nested repository can't slip past its own policy, and an external image whose last path segment happens to match a signed local name isn't checked against the wrong entry. Second, verification returns the manifest *digest* it verified, and the agent deploys that digest-pinned reference (`myapp@sha256:…`) instead of the tag. A tag is mutable; someone can re-point it between the moment you verify and the moment the runtime pulls. The signature covers the digest, so the digest is what runs.

### Raft integration

Signatures attach to manifests via an `AttachSignature` Raft command. This is a separate operation from `ManifestCommit` because signing happens after push (the build job pushes first, then signs). The state machine adds the signature to the existing manifest entry:

```rust
RaftRequest::AttachSignature(attach) => {
    self.state.manifest_catalog.apply_attach_signature(attach);
}
```

Once written to Raft, the signature is replicated to all council nodes. The scheduler reads it directly from `DesiredState` without re-verifying -- first-write wins.

### Cosign, for images we didn't build

Everything above covers images that live in Pickle. Most clusters also run images somebody else built: `nginx`, a Chainguard base, your company's images on GHCR. We can't sign those, and the people who did sign them didn't use our format. They used cosign.

Before writing a line, we went and looked at what real images publish, with nothing but `curl` against the registry API. For each image we resolved a tag to its digest, then asked for the tag `sha256-<hex>.sig` (cosign's classic layout) and for the OCI referrers of that digest (where the newer Sigstore bundle lives):

| Image | `.sig` tag | Referrers | Signed with |
|-------|-----------|-----------|-------------|
| `cgr.dev/chainguard/static` | yes | none | keyless (Fulcio certificate) |
| `gcr.io/distroless/static-debian12` | yes | none | keyless |
| `ghcr.io/sigstore/cosign/cosign` | yes | not supported | keyless |
| `ghcr.io/fluxcd/source-controller` | yes | not supported | keyless |
| `docker.io/library/nginx` | no | none | not signed with cosign |
| `quay.io/prometheus/prometheus` | no | none | not signed with cosign |

So the classic `.sig` tag is what's out there. Every one of those signatures is keyless, though: a short-lived Fulcio certificate rather than a key you could put in a config file. Checking those means trusting Sigstore's roots and their rotation, which is a bigger job and a separate one. What we built first is the part a team can use today: you sign your own images with `cosign sign --key`, list the public key, and a node only runs what that key signed.

One more surprise. cosign 3 writes the new bundle format by default, as a referrer, and you have to ask for the old layout with `--new-bundle-format=false` (deprecated already). The bundle will be next, and the payload inside it is the same.

#### What cosign actually signs

For `ghcr.io/acme/web@sha256:5a90…`, cosign pushes a second image into the same repository, tagged `sha256-5a90….sig`. Each of its layers has the media type `application/vnd.dev.cosign.simplesigning.v1+json`, and the layer's bytes are a tiny JSON document:

```json
{"critical":{"identity":{"docker-reference":"ghcr.io/acme/web"},
  "image":{"docker-manifest-digest":"sha256:5a90…"},
  "type":"cosign container image signature"},"optional":null}
```

The signature isn't in the layer. It sits in the layer's `dev.cosignproject.cosign/signature` annotation in the manifest: base64 of an ASN.1 DER ECDSA P-256 signature over those exact payload bytes. That's the same curve and encoding `relish sign` uses, which is why `ring` covers it and we didn't add a crypto crate. Only the message differs: cosign signs the payload, we sign the digest string.

#### The verifier

`src/pickle/cosign.rs` has three steps: read the key, fetch the payloads, verify.

A `cosign.pub` file is a PEM `PUBLIC KEY` block holding a DER SubjectPublicKeyInfo. `ring` wants the raw 65-byte point instead. For P-256 the DER wrapper is always the same 26 bytes, so we strip them rather than pull in an ASN.1 parser:

```rust
match der.strip_prefix(&P256_SPKI_PREFIX[..]) {
    Some(point) if point.len() == P256_POINT_LEN && point[0] == 0x04 => Ok(Self {
        point: point.to_vec(),
    }),
    _ => Err(CosignError::InvalidKey(/* … */)),
}
```

`strip_prefix` on a slice returns `Option<&[u8]>`: `Some(rest)` when the slice starts with the prefix, `None` otherwise. The `if` after the pattern is a *match guard*. The arm only matches when the pattern fits and the condition holds, so a short key, a compressed point or an RSA key all fall through to the `_` arm. Python has nothing quite like it; in Go you'd write the `if` inside the `case`.

Fetching goes through the `UpstreamRegistry` trait the pull-through cache already uses, so the verifier doesn't know or care whether it's talking to GHCR or a test registry. `fetch_root` reads the `.sig` manifest, and `fetch_blob` reads each payload. We hash every payload against its layer digest before we keep it. When the cache is on, `ClusterSource::cosign_signature` caches the `.sig` image under `cache/<host>/<repo>` like any other tag, so the cluster asks upstream once and every later check reads the cluster's copy.

Verification is where the order matters:

```rust
if !keys
    .iter()
    .any(|key| key.verifies(&signed.payload, &signature))
{
    return Err("signature doesn't verify under any trusted key".to_string());
}
// Signed by a trusted key, so the bytes are the signer's; now read them.
let payload: Payload = serde_json::from_slice(&signed.payload)
    .map_err(|e| format!("signed payload isn't a cosign payload: {e}"))?;
```

We check the signature *before* we parse the JSON. Until a trusted key has vouched for those bytes they're attacker input, and there's no reason to hand attacker input to a parser when a byte comparison will do. Once the signature holds, the payload must name the digest the image was bound to. Without that check, a perfectly valid signature for last month's image would vouch for this month's.

The payload's field names have hyphens in them, which Rust identifiers can't. `#[serde(rename = "docker-manifest-digest")]` maps the JSON name onto a normal field, and `#[serde(rename = "type")]` does the same for `type`, a reserved word in Rust. Serde ignores fields a struct doesn't declare, so `identity` and `optional` never get parsed at all.

Any payload that verifies under any trusted key is enough. A repository signed by two teams, or re-signed after a key rotation, carries several layers, and one good one is all we need. When nothing verifies, the error lists why each payload failed, so "signed with the wrong key" and "signed, but for a different digest" read differently at 3 a.m.

#### Testing against the real thing

It's easy to write a verifier that agrees with your own signer and with nothing else. So the fixtures in `tests/fixtures/cosign/` come from cosign itself: we pushed a one-file image to a throwaway local registry (`crane registry serve`), ran `cosign sign --key cosign.key --tlog-upload=false --new-bundle-format=false`, checked it with `cosign verify`, and saved the image, the `.sig` manifest, the payload, the signature and both public keys. The private key wasn't kept.

The unit tests read those files with `include_bytes!`, a macro that embeds a file's bytes into the test binary at compile time, so the tests can't run against a missing fixture. Alongside the one that should pass, they cover the refusals: another key, a payload for another digest, a payload edited after signing, a missing `.sig` tag, no keys at all. Two tests in `tests/suite/pickle_cluster.rs` push the same bytes into an in-process Pickle standing in for the upstream registry and fetch them over the real OCI protocol, once directly and once through the pull-through cache. The cache test also counts requests, to show a second check doesn't touch upstream.

The policy around it came later in this chapter: the upstream rules (`[[images.trust_policy.upstream]]`, "Saying which registries you trust") take `require_signatures` and `cosign_keys`, and Bun runs the verifier before every deploy ("A check that waits for the network").

## SecurityState in Raft

The CA hierarchy, API tokens, join tokens, age keypairs, and OIDC signing config all live in a single `SecurityState` struct. During `relish init`, this struct is generated alongside a 32-byte master secret. The master secret wraps all private keys using HKDF + AES-256-GCM. The struct itself (with its wrapped keys) is safe to replicate, but the master secret must stay off the wire.

### Two files from init

When you run `relish init`, two sensitive files appear alongside the node config:

```
mycluster-master.key              # hex-encoded 32-byte master secret (0o600)
mycluster-security-bootstrap.json # full SecurityState as JSON
```

The master key file is the crown jewel. Lose it and you can't unwrap any CA private key, which means you can't sign new node certificates, workload certificates, or JWTs. Back it up, but never with the root CA backup `relish init` wrote: the master key opens everything on the cluster, and the root backup is the one thing the cluster can't open (Chapter 4 explains why).

The bootstrap file is a one-time transfer mechanism. When `bun` starts for the first time, it loads the JSON and writes a `SecurityStateInit` command to Raft. After that, SecurityState lives in Raft and replicates to every council node automatically. The file itself stays on disk; it holds no root key.

### Turning mTLS on: the mode matrix

Persisting identities and building handshake-true configs is nothing until a real listener uses them. The Raft RPC transport is the first to get wrapped. Whether it does is decided by a small matrix, evaluated once at startup, driven by two inputs: is there an identity on disk, and is `[security] require_mtls` set?

| `require_mtls` | identity on disk | what happens |
|---|---|---|
| false | absent | plaintext, as before |
| false | present | plaintext, with a warning to set `require_mtls` |
| true | present | Raft RPC requires client certs; peers dialled over mTLS |
| true | absent, bootstrap node | refuse to start — run `relish init` |
| true | absent, joiner | refuse to start — run `relish join`, then restart |

The two "refuse to start" rows are the important ones. A node that is told to require mTLS but has no certificate cannot speak the internal transport, so rather than limp along in a half-secured state it stops with the exact command that fixes it. This is the deliberate cost of the restart-after-join model: a joiner enrols (writes its identity to disk), then restarts, and on the second boot the identity is present and the matrix lands on the mTLS row. One extra restart per node, once, in exchange for never running in an ambiguous partial-TLS state.

Wiring it through the runtime is mechanical once the pieces from earlier in the chapter exist. `cluster::runtime::start` builds a `TlsAcceptor` from `build_mtls_server_config` and a `TlsConnector` from `build_mtls_client_config`, both sharing one `CrlHandle`. The acceptor goes to `serve_raft_rpc`; the connector goes to the network factory via `new_tls`. The frame read/write functions became generic over `AsyncRead + AsyncWrite` so the exact same code serves a plain `TcpStream` or a `tokio_rustls` stream — the only fork is one `match` on whether TLS is configured. And the `CrlHandle` is handed back to `bun`, whose existing token-refresh ticker now also copies the latest CRL from Raft into it every five seconds, so a `RevokeCertificate` takes effect on a peer's next handshake without anyone restarting anything.

The reporting transport is the second internal listener, and because it was built to the same shape as the Raft transport, extending it is almost copy-paste: `TcpReportingTransport::bind_tls` takes the same optional acceptor and connector, its accept loop and framing became generic over the stream type exactly as the Raft codec did, and `cluster::runtime` hands it the identical acceptor and connector it built for Raft. One `CrlHandle`, one identity, three listeners all revoking in lockstep. The lesson worth keeping: when two transports share a shape, securing the second is a fraction of the work of securing the first. It pays to make your byte-shovelling code generic over the stream before you have a second stream type, not after.

### The third listener is a different animal

The agent API is the third listener, and it does not fit the Raft mould. Raft and reporting are node-to-node: both ends are cluster members with certificates, so requiring a client cert is exactly right. But the API is also reached by the `relish` CLI and by browsers, and neither of those has a node certificate. Require a client cert there and you've locked out every human operator.

So the API gets its own server config, `build_api_server_config`, built with `WebPkiClientVerifier::builder(...).allow_unauthenticated()`: it *offers* client-cert auth (a peer node that presents one is verified and CRL-checked exactly as on the Raft transport) but does not *require* it. A connection with no client cert completes the handshake and falls through to the bearer-token / session-cookie layer from the previous chapter. One subtlety cost a test run: wrapping `WebPkiClientVerifier` in our own `RevocationCheckingClientVerifier` silently reverted the "optional" part, because the `ClientCertVerifier` trait defaults `client_auth_mandatory()` to `true` and our wrapper hadn't overridden it. The fix is to delegate that method (and `offer_client_auth`) to the inner verifier so the API config's "unauthenticated is fine" and the Raft config's "cert required" both flow through. The lesson: when you wrap a trait object, audit *every* defaulted method, not just the ones you meant to change.

Serving axum over TLS needs a hand-rolled accept loop — `axum::serve` takes a plain listener — but it's the same shape the ingress proxy already uses: accept, hand the TCP stream to a per-connection task, run the TLS handshake there (so a slow handshaker can't wedge the accept loop), then feed the decrypted stream to hyper.

The other half is the clients. Turning on API TLS breaks the cluster instantly if the callers keep dialling `http://peer:9117` — placement reconcilers, metric and log fan-out, batch dispatch, build delegation, upgrade directives all talk to peer APIs. Rather than scatter scheme-and-client logic across five subsystems, they share one `ClusterHttp` value: a scheme (`http` or `https`) plus a reqwest client that trusts the cluster CA. `bun` builds it once from the identity at startup — `ClusterHttp::secure(...)` when mTLS is on, `ClusterHttp::plaintext()` otherwise — and hands it to the API state, the reconciler and the upgrade orchestrator. Every peer URL is now `cluster_http.url(authority, path)`, so the scheme is decided in exactly one place. The clients present no client certificate: node-to-node calls still authenticate with the service token, which now simply rides inside TLS instead of over the wire in the clear. And because a node cert's SAN is the node id rather than its IP, that CA-trusting client (like the CLI's `--ca-cert` mode) skips hostname verification — the CA pin is the guarantee, not the name.

The Pickle registry is deliberately *not* on this list. It's a fourth listener with its own exposure story — it serves content-addressed blobs and needs an auth story of its own — so it stays plaintext-and-firewalled for now, tracked as a separate piece of work. Three of the four internal listeners speak mTLS; the fourth is honest about not yet doing so.

### How it fits into Raft

`SecurityState` is a field on `DesiredState`, the struct that the Raft state machine maintains:

```rust
pub struct DesiredState {
    pub apps: HashMap<AppId, AppSpec>,
    pub scheduling: HashMap<AppId, Vec<Placement>>,
    pub manifest_catalog: ManifestCatalog,
    // ... other fields ...
    pub security_state: SecurityState,
}
```

Six new `RaftRequest` variants handle security state mutations:

- `SecurityStateInit` -- initial bootstrap from the JSON file
- `CreateJoinToken` / `ConsumeJoinToken` -- join token lifecycle
- `CreateApiToken` / `RevokeApiToken` -- API token management
- `AllocateSerial` -- monotonically incrementing certificate serial counter

Every mutation goes through Raft consensus, so all council nodes see the same sequence of token creations, revocations, and serial allocations. No two nodes can accidentally issue the same serial number.

### The master secret stays in memory

Council nodes load the master secret from the key file at startup and hold it in memory:

```rust
pub struct CouncilNode {
    raft: Raft<TypeConfig>,
    state_machine: CouncilStateMachine,
    wrapping_ikm: Option<[u8; 32]>,  // in-memory only
}
```

When a node needs to sign a workload CSR or issue a join certificate, it reads the wrapped CA private key from `SecurityState` (in Raft), unwraps it with the in-memory master secret, performs the cryptographic operation, and discards the unwrapped key. The master secret never appears in Raft, never crosses the network, and never touches disk except in the original key file.

## Token management

API tokens live in `SecurityState.api_tokens` and are managed through Raft. `relish token create` generates a token (only its SHA-256 digest is stored), `relish token list` shows active tokens via the `/v1/token/list` endpoint, `relish token rotate` gives one a new secret via `/v1/token/rotate`, and `relish token revoke` removes a token via `/v1/token/revoke`.

`relish token list` used to print `created_at` exactly as the API sent it, Unix seconds, and ignored `expires_at` altogether, so the one thing you most want to know about a CI token (when does it stop working?) was missing. The client now deserialises the response into a typed `TokenSummary` with `expires_at: Option<u64>` instead of poking at a `serde_json::Value`, and the table shows UTC times plus `never`, `(in 30d)` or `(expired)`. The `time` crate, already a dependency for certificate validity windows, does the calendar arithmetic: `OffsetDateTime::from_unix_timestamp` returns a `Result`, because an `i64` of seconds can land outside the years it can represent. The rendering is a pure function of the token list and "now", so an `insta` inline snapshot pins the whole table, and a change in the output shows up as a diff in the test source rather than a vague assertion failure.

The list endpoint reads the council's security state directly. The revoke endpoint writes a `RevokeApiToken` command to Raft, which removes the token from the state every replica applies. Authentication reads each node's token store, though, not that state, so a revoke has one more step ([below](#the-other-three-writes)).

### When was this token last used?

The question you ask before revoking a CI token is "is anything still using it?", and for a long time the list couldn't answer it. It now shows each token's scope and when it was last used. The obvious place to keep "last used" is next to the token, in `SecurityState`. We didn't, and it's worth saying why.

`SecurityState` lives in Raft. Every change to it is a log entry: proposed to the leader, replicated to a majority, applied on every council member, and eventually written into a snapshot. Recording a use there would turn every authenticated request (including every `relish status`, every dashboard refresh) into a replicated write. Reads would cost as much as deploys, and a follower answering a request would have to forward a write to the leader just to say "I saw this". That's a lot of machinery for a timestamp nobody needs to be exact.

So each node keeps its own, in memory:

```rust
pub type TokenLastUsed = Arc<RwLock<std::collections::HashMap<String, u64>>>;
```

`type` here declares an *alias*, not a new type: `TokenLastUsed` is just a shorter name for that nesting of `Arc` (shared ownership), `RwLock` (many readers or one writer) and `HashMap`. The map is keyed by the token's principal id, `token:<sha256 of its hash>`, not its name, because a name can be revoked and reused while the principal can't. When `auth_middleware` authenticates a token, it takes the write lock for one insert and lets go. `GET /v1/token/list` then does what the other cluster views do: it asks every live member for its share with `local=true` (so they don't fan out again), keeps the latest time per principal, and names any member that didn't answer. A node that restarts forgets what it saw, so the answer can under-report a token's last use but never invent one. For a question like "can I revoke this?", that's the safe direction to be wrong in.

The peers ask each other with the cluster's internal service token, and the token routes refuse that principal outright (it exists for node-to-node fan-out, not user management). The list makes one exception: with `local=true`, the service principal may read a node's own answer. It still can't ask for the cluster-wide list, and it still can't mint or revoke anything.

### Sweeping expired tokens, but never the last Admin

An expired token gets a `401` the moment its expiry passes, so removing it from the store isn't about security. It's about not keeping dead credentials around forever. Every hour the leader proposes `SweepExpiredApiTokens { now_unix_ms }`, and the state machine removes tokens that expired more than a day ago (the day of grace means `token list` still shows *why* a client started failing).

Notice that the request carries the time. The state machine doesn't read the clock, because each replica applies the entry at a slightly different moment, and a token right on the boundary could vanish on one member and survive on another. With `now` in the entry, `tokens_to_sweep(tokens, now)` is a pure function, so every replica removes exactly the same tokens. Ties (two tokens expiring in the same millisecond) are broken by name for the same reason.

The rule that took the most thought is what the sweep must *not* remove. Remember the bootstrap window: an empty token store means "this cluster hasn't been set up yet", and the middleware lets everyone in. `RevokeApiToken` already refuses to remove the last Admin for that reason. A sweep that dutifully deleted every expired token would undo that protection on a timer. A cluster whose only tokens had all expired would wake up one night with an empty store and an open API.

So the sweep keeps the last Admin, even an expired one (the one that expired most recently, if there are several), and it never empties the store, even if there's no Admin left at all. The token it keeps can't authenticate anyone, but its presence keeps the store non-empty, and a non-empty store means the API stays closed. A test pins that from the other side: a store whose every token has expired still answers an anonymous request with `401`.

The revoke guard had the opposite gap for a while (#2014). It counted every Admin, expired or not, so with one live Admin and one expired one, revoking the live one passed: two Admins, after all. What was left was a store with one Admin token that couldn't authenticate anyone, and nobody could mint a new one. The guard now asks the question that matters, "would a usable Admin be left?", so it counts only Admins that haven't expired and aren't scoped: a namespace-scoped Admin can't create or revoke tokens (`require_unscoped`), so it can't replace root either. And it gets "now" the same way the sweep does: `RevokeApiToken { name, now_unix_ms }` carries the clock of the node that proposed it, so every replica judges expiry at the same instant. An expired Admin can still be revoked while a live one remains, and the only Admin in the store still can't be, expired or not, for the bootstrap-window reason above. The tests `revoke_refuses_to_remove_the_last_unexpired_admin_token` and `revoke_refuses_to_remove_the_last_unscoped_admin_token` set up exactly those pairs, and the refusal says which rule it hit, so an operator with one expired Admin isn't told it's "the last unexpired" one.

Each removal is audited like a revoke. The leader records a `token.expired_swept` event per token, with principal `system`, since no person asked for it.

### Rotating a token without an outage

Picture a CI token baked into forty pipelines. It leaked, or it's simply old, and you want a new one. Before rotation existed, the only way was revoke-and-recreate: revoke, and every pipeline fails until someone pastes the new secret into each one. Create the new one first under another name, and now `[permission]` specs, dashboards and runbooks all name the wrong token. Neither is great.

`relish token rotate ci` gives the token a new secret under the same name, and the old secret keeps working for a grace period (24 hours unless you say otherwise). You roll the new secret out, and the old one quietly stops. A leaked secret gets `--grace-hours 0`, which ends it on the spot.

Where does the old secret live for those 24 hours? We considered keeping it as a second token with a hidden name, and dropped the idea: names are unique in the store, revoke and the sweep reason about names, and a hidden twin would have to be taught to every one of them. Instead `ApiToken` grew one optional field:

```rust
pub struct ApiToken {
    // ... name, token_hash, token_salt, role, scope, expires_at, created_at
    #[serde(default)]
    pub previous_secret: Option<PreviousSecret>,
}

pub struct PreviousSecret {
    pub token_hash: Vec<u8>,
    pub token_salt: Vec<u8>,
    pub valid_until: SystemTime,
}
```

Validation now checks the current hash and then, if there is one, the previous hash, and returns *which* matched:

```rust
pub enum MatchedSecret {
    Current,
    Previous,
}
```

The answer matters because of the principal. Back in "When was this token last used?" a token's principal became `token:<sha256 of its hash>`, so that a reused name never inherits anything. Rotation changes the hash, so it changes the principal, and the old secret keeps its own. A dashboard session is keyed by the principal that logged in, so a session opened with the old secret checks the *old* secret's `valid_until` on every request and ends with it. We didn't write any session-ending code for rotation. The identity we chose earlier did the work.

Like the sweep, the rotation is decided before it reaches Raft. The node that takes the request mints the secret, hashes it, reads the clock once and proposes a `RotateApiToken(TokenRotation)` carrying the new hash, the new expiry and the old secret's grace end. The state machine just installs it:

```rust
pub fn apply_rotation(token: &mut ApiToken, rotation: &TokenRotation) {
    let old_hash = std::mem::replace(&mut token.token_hash, rotation.token_hash.clone());
    let old_salt = std::mem::replace(&mut token.token_salt, rotation.token_salt.clone());
    token.previous_secret = rotation
        .previous_valid_until
        .map(|valid_until| PreviousSecret {
            token_hash: old_hash,
            token_salt: old_salt,
            valid_until,
        });
    token.created_at = rotation.rotated_at;
    token.expires_at = rotation.expires_at;
}
```

`std::mem::replace` deserves a word if you come from C or Go. In C you'd copy the old pointer out and assign the new one; in Go you'd do the same with a slice header. Rust won't let you simply *move* a field out of a struct you only borrowed (`&mut token`), because for a moment the struct would have a hole in it. `mem::replace` does both halves as one operation: it puts the new value in and hands you the old one, so the struct is never incomplete and the old bytes move into `PreviousSecret` without a copy. Its sibling `mem::take` does the same with the type's default value.

A second rotation replaces the previous secret, so at most two secrets ever work for one token. And unlike a revoke, a rotation may touch the last Admin. The store still has the same Admin afterwards, just with a new secret, so the bootstrap window stays shut.

Two smaller decisions. The new secret gets the same lifetime *length* the old one had, so a 90-day token stays a 90-day token instead of quietly becoming permanent. And the old secret never outlives the old expiry: rotating a token that expires in an hour gives its old secret an hour, not a day. `Option::filter` keeps that tidy:

```rust
let previous_valid_until = now
    .checked_add(grace)
    .map(|until| stored.expires_at.map_or(until, |at| until.min(at)))
    .filter(|until| *until > now);
```

`filter` turns `Some(x)` into `None` when the closure says no, so a zero grace, or a token already past its expiry, ends the old secret at once with no special case.

The node you asked also installs the rotation in its own token store straight away, so the new secret works on the very next request there. The other nodes catch up on their five-second refresh from Raft, and since the old secret keeps working meanwhile, nobody notices the gap.

### A create that works on any node

`token create` didn't get that treatment at first, and a claims evaluation of 0.2.0 caught it twice over (#1496). On a follower the handler went straight to `council.write`, which refuses anywhere but the leader, so a script creating tokens on a three-node cluster failed about two times in three with `503`, depending on which node it reached. And a token that *was* created got a `401` for up to five seconds on the node that made it, because that node was waiting for its own refresh. Unlike a rotation, a new token has no old secret to fall back on, so here people really do notice the gap.

The first half is the same fix as every other leader-only write: ask `council_to_forward_to` whether this node can prove it leads and, if it can't, hand the raw body to `forward_to_leader` with the caller's own `Authorization` header. The follower forwards before it looks at `[permission]` specs or picks a default lifetime, because those answers belong to the leader. Its replica might be a moment behind, and a spec it hasn't seen yet shouldn't change what a token inherits. The leader repeats the role checks against the caller's credential, so forwarding grants nothing.

The second half is more interesting on a follower. On the leader, `council.write` returns once the entry is applied, so the token is right there to copy into the store. But the follower only sees the leader's answer, and that holds the plaintext, not the stored record. What should it install?

We could have rebuilt an `ApiToken` from the answer, but that's a second copy of the record that can disagree with the first, and the next refresh would delete it if the replica was still behind. We could have had the leader send the record back, but that puts a hash in a response meant for a client. Instead the follower hashes the secret from the answer and waits for its own replica to apply a token with that hash:

```rust
pub async fn applied_api_token(
    &self,
    token_hash: &[u8],
    within: std::time::Duration,
) -> Option<crate::sesame::types::ApiToken> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let token = self
            .state_machine
            .read_desired(|state| {
                state
                    .security_state
                    .api_tokens
                    .iter()
                    .find(|token| token.token_hash == token_hash)
                    .cloned()
            })
            .await;
        if token.is_some() || tokio::time::Instant::now() >= deadline {
            return token;
        }
        tokio::time::sleep(API_TOKEN_POLL).await;
    }
}
```

`read_desired` takes a closure and runs it under the state machine's read lock, so we borrow the list and clone the one token we want, not the whole desired state. `.cloned()` turns the `Option<&ApiToken>` from `find` into an `Option<ApiToken>`, which is what lets the value outlive the lock. In Go you'd copy the struct by hand before unlocking, and nothing would stop you forgetting. Here the borrow checker refuses to let a reference escape the closure.

Replication takes a few heartbeats, so the loop gives up after two seconds. A node lagging further than that still answers, since the token *is* committed, and it picks the token up on its next refresh. The only thing the caller loses in that case is the "at once".

To read the leader's answer without losing it, the handler takes the `Response` apart:

```rust
let (mut parts, body) = answer.into_parts();
let bytes = match axum::body::to_bytes(body, limit).await { /* ... */ };
// ...parse the secret, install the token...
Response::from_parts(parts, axum::body::Body::from(bytes))
```

`into_parts` consumes the response and hands back its status and headers separately from its body, and `to_bytes` reads the body into memory, up to a limit. A response body is a stream you can read once, so reading it means building a new response. The ownership rules make that obvious: after `into_parts` the original `answer` is gone, and using it again is a compile error.

The other nodes still caught up on their five-second refresh, so a client behind a load balancer could land on a third node and get a `401` for a moment. The issue asked for the node you spoke to, and that's what the fix promised. "Every node at once" below closes the rest of the gap.

### The other three writes

`token create` wasn't alone. `token rotate`, `token revoke` and `join-token create` all went straight to `council.write` as well, so each answered `503` on a follower (#1506). Forwarding them is the same few lines, with one small helper, `forward_token_write`, wrapping `forward_to_leader` in a timeout. The follower forwards before it reads its replica or mints anything, so a rotation's new secret and a join token's plaintext only ever exist on the leader. What's worth a closer look is what happens after the leader answers, because the three writes differ.

A rotation is the easy one. The answer holds the new secret, exactly like a create's, so `install_forwarded_token` works unchanged: hash the secret, find the record in this node's replica, copy it into the store. That record already says what became of the old secret, so `--grace-hours 0` ends a leaked secret on the follower with no special case. We dropped the leader's own `apply_rotation_locally` at the same time, since copying the record does the same job and now there's only one way in.

A join token needs nothing at all. It lives in Raft, not in the token store, so the follower only hands the answer back.

A revoke is the one that deserves the worry. A create that's late means someone gets a `401` and tries again. A revoke that's late means a token you just revoked *keeps working*, and revoke is what you run when something has gone wrong. Here's the embarrassing part: writing the test for the follower found the same bug on the leader. `token_revoke_handler` never touched the store at all, so on any node, leader included, a revoked token carried on working until the next refresh, up to five seconds after `relish token revoke` said it was gone. Nobody noticed, because you don't normally test a token right after killing it.

So take it out of the store. That's one line, with `Vec::retain`, which keeps the elements its closure says yes to (`slices.DeleteFunc` is the Go equivalent, with the opposite sense):

```rust
store.write().await.retain(|token| token.name != name);
```

But *when*? Do it the moment the leader answers, and the five-second refresh can undo it. Remember what a refresh does: it copies the replica over the store, and on a follower the replica may not have applied the revoke yet. Taking a token out and having a refresh put it straight back is the failure we're fixing, with extra steps. So `drop_revoked_token` waits first, up to the same two seconds a create waits, until the replica holds no token by that name, and only then touches the store. After that, any refresh that starts finds the token gone.

That leaves a refresh already in flight, which read the replica just before the revoke applied and is about to write. It's a tiny window, and it's the kind of window a soak finds at 3 a.m. The obvious fix is to hold the store's write lock across the replica read, and we decided against it: the read waits on the state machine's lock, and building a Raft snapshot holds that lock while it serialises everything, so every authenticated request on the node would queue behind a snapshot. Instead the refresh does a compare-and-swap by hand:

```rust
let seen = store.read().await.clone();
let tokens = council.api_tokens().await;
replace_tokens_unless_changed(store, &seen, tokens).await;
```

`replace_tokens_unless_changed` takes the write lock, and only writes if the store still equals `seen`. If a handler got in between, that tick does nothing and the next one, five seconds later, catches up. `ApiToken` derives `PartialEq`, and comparing a slice compares its elements one by one, so `current.as_slice() == seen` is all the comparison takes. `api_tokens()` is new too. It clones only the token list under the read lock, where `security_state()` then cloned the whole desired state to throw most of it away (it no longer does; see [How fresh is "the current state"?](#how-fresh-is-the-current-state)), and this runs on every tick on every node.

What if the replica is more than two seconds behind? We can't wait for ever, and the write has committed, so the node drops the token from its store anyway and answers. A refresh from that lagging replica can bring it back until the replica catches up, though, and a silent "revoked" would be a lie. So the answer says so: `token ci revoked, but this node's replica is behind: it may accept the token again until it catches up`. Only a revoke gets that warning. A rotated secret on a lagging node just gets a `401` until it catches up, and the caller still has the secret. The one gap we left is a zero-grace rotation through a node that far behind: the old secret works there until the replica catches up, and the answer doesn't say so.

The other timeout is the leader not answering at all, and here each route loses something different, so each caller of `forward_token_write` passes its own error. After 20 seconds the write may or may not have committed. (It was 10 seconds until [#2055](https://github.com/reliaburger/reliaburger/issues/2055) gave the leader's own council write a 10-second deadline. The leader can spend 3 seconds proving it leads, then up to 10 on the write, then 2 waiting for its replica, so a 10-second backstop could give up on a healthy leader. The test `the_token_forward_backstop_outlasts_the_leaders_own_deadlines` adds those up.) A revoke loses nothing: revoking again is safe, because revoking a name that's gone is a no-op. A create or a rotation may have lost the only copy of a secret. A rotation is the nasty one, because the obvious reaction is wrong. A second rotation replaces the previous secret, so the secret your clients still hold stops at once, grace period or no grace period, and they get an outage instead of an overlap. The error tells you to look at the token's created time in `relish token list` first (a rotation moves it). And a join token may leave a hash behind that nobody has the plaintext for. Nothing can use it, and it expires by itself.

Writing the join-token test turned up one more. `join_token_create_handler` matched `Ok(_)` and answered `200` with a plaintext, even when the state machine had refused the entry because the node is retired. The caller got a credential that existed nowhere. Now a refusal is a `409`, like everywhere else. `Ok` from `council.write` means "the entry applied", not "the state machine agreed", and `CouncilResponse::Refused` is the second question. The compiler can't ask it for you past a wildcard arm.

`join-token list` and `join-token revoke` came later (#1893), and at first they repeated the old pattern: read the node's own replica, then write. On a follower, revoke then called `council.write`, which answers `503` there. On a follower that hadn't yet applied a token the leader had just committed, the replica held nothing for that node id, so there was nothing to write, and the answer was `200` with `"revoked": 0`. Both now start the way create does, with `council_to_forward_to`, and the leader does the reading and the writing. The list is a `GET`, so it goes through `forward_get_to_leader`, and both are wrapped in the same timeout, 20 seconds today. The proxy passes on the leader's body but not its headers, so a small helper, `with_json_content_type`, labels a successful answer as JSON again, which is what create already did inline. Every join-token route now asks who leads before it touches the replica.

### Streams that outlive their token

All of that stops the *next* request. A followed log, the event stream and their WebSocket twins aren't a next request: the middleware authenticates them once, when they open, and then they run for as long as the client stays connected. Revoking a token, or its expiry passing, left them delivering until the TLS connection's one-hour lifetime cut them off, and on a plaintext loopback listener, never ([#2399](https://github.com/reliaburger/reliaburger/issues/2399)). Revoke is what you run when a token has leaked, so this was the one place where "stops at once" mattered most and held least.

The fix is a small handle the middleware leaves beside the `AuthContext`, a `CredentialWatch`. It holds the token store and the principal id (or, for a browser session, the session store and its id; for a workload JWT, its `exp`), and it has one method, `is_live`, which applies exactly the rules the middleware applies to a new request, grace periods included. The service principal and the bootstrap window get no watch, so the node-to-node fan-out streams carry on as before. A stream then waits on this:

```rust
pub async fn credential_ended(watch: Option<CredentialWatch>) {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(CREDENTIAL_RECHECK_INTERVAL).await;
        if !watch.is_live().await {
            return;
        }
    }
}
```

`std::future::pending()` is a future that never completes: with nothing to watch, the stream never ends for this reason. We poll every 15 seconds, the SSE keep-alive period, instead of pushing revocations to each stream. The store is a plain `RwLock<Vec<ApiToken>>` refreshed from Raft every five seconds, so a channel per principal would be more machinery for a few seconds' gain.

For the SSE responses, one helper wraps the body after the handler has built it. `end_with_credential` leaves anything that isn't `text/event-stream` alone, so a refusal or an ordinary answer passes through, and otherwise ends the body once `credential_ended` resolves, sending one farewell event first. For a log or event stream that's a `warning` event, which `relish logs -f` already prints to stderr; for `relish apply --wait`, `relish rollback` and `relish scale` it's an `ApplyEvent::Error` saying the deploy itself carries on. The stream combinator inside is `futures_util::stream::unfold`, which builds a stream from a state and an async closure that returns the next item and the next state, or `None` to stop:

```rust
futures_util::stream::unfold(state, |(mut stream, mut ended, farewell)| async move {
    let farewell = farewell?;
    tokio::select! {
        item = stream.next() => item.map(|item| (item, (stream, ended, Some(farewell)))),
        () = &mut ended => Some((farewell, (stream, ended, None))),
    }
})
```

The farewell rides in the state as an `Option`. Once it has been sent the state holds `None`, and `farewell?` ends the stream on the next poll. (`?` works on `Option` as well as `Result`: on `None` it returns `None` from the closure's future.) Wrapping the whole response, rather than each handler's stream, is what let the deploy and job progress streams pick the check up without threading a watch through every function between the handler and the job runner. It also means a handler has to remember to wrap it. `relish scale`, added later (#2176), streams the same apply progress and was missed: a scale started by a token revoked meanwhile kept streaming until it finished ([#2526](https://github.com/reliaburger/reliaburger/issues/2526)). Its two streaming returns, the leader's own apply and a follower's forward to the leader, now go through `end_with_credential` too. `a_scale_progress_stream_ends_once_its_token_expires` points a follower at a fake leader whose stream never ends, so only the credential check can end the answer.

The WebSocket sessions are loops around `tokio::select!`, so they take the future as one more branch:

```rust
let credential_ended = crate::sesame::auth::credential_ended(watch);
tokio::pin!(credential_ended);
loop {
    tokio::select! {
        () = &mut credential_ended => {
            let _ = socket.send(credential_ended_close()).await;
            return;
        }
        // ... frames and the client's messages
    }
}
```

`select!` would build a fresh future from `credential_ended(watch)` on every turn of the loop if we wrote the call in the branch, restarting its timer each time a log line arrived. So we make it once and poll it by `&mut` reference. Polling through a reference needs the future pinned (it may hold references into itself across `.await`s, so it mustn't move), and `tokio::pin!` pins it on the stack. The Close frame carries code 1008, policy violation, and the same reason the SSE warning gives.

The tests drive real sockets, because an in-process `oneshot` request can't hold a stream open. `an_open_event_stream_ends_once_its_token_is_revoked` opens `/v1/events?follow=true` with a read-only token, revokes it, records an event, and checks the body ends with the warning and without the event. `an_open_log_websocket_closes_once_its_token_expires` gives a token two seconds to live and waits for the 1008 Close. `an_open_event_stream_outlives_its_recheck_while_the_token_is_valid` is the twin that keeps us honest the other way. Under `cfg!(test)` the re-check runs every 200 ms, so none of them waits 15 seconds.

### Every node at once

The moment a token is created and the moment it's first used used to be minutes apart, with a human in between. Then agents arrived. The agent gym creates a read-only token for each run and hands it to the solver, which calls `relish agent context` straight away. `context` asks every node for its own diagnostics, events and faults, with the solver's token. On a local model's runs of the partitioned-node scenario, the answer listed sixteen `401: invalid token` errors from the two followers, and the model stopped there and blamed the wrong node.

The partition looked like the obvious suspect, since a node cut off from the council can't apply a token created after the cut. But the healthy follower answered `401` too. Timing a fresh token on a healthy three-node cluster showed why: the leader accepted it at once, and both followers turned it away for between 2.5 and 4.8 seconds, until their next refresh. The partition had nothing to do with it. With the fix below, the same scenario's `context` shows no `401` from any node.

So the state machine now says when the tokens change. Next to the GitOps trigger watch, `CouncilStateMachine` keeps a `watch::Sender<Vec<ApiToken>>`, and after each applied batch and each installed snapshot it does this:

```rust
fn publish_api_tokens(&self, state: &DesiredState) {
    let tokens = &state.security_state.api_tokens;
    self.api_tokens.send_if_modified(|current| {
        if current == tokens {
            false
        } else {
            current.clone_from(tokens);
            true
        }
    });
}
```

`send_if_modified` hands the closure a mutable borrow of the channel's value, and wakes the receivers only if the closure returns `true`. So an entry that doesn't touch the tokens costs one comparison of a list of tens of tokens and wakes nobody. `clone_from` copies into the existing `Vec`, reusing its allocation where it can. Why compare the lists, rather than match on the requests that change tokens? There are at least six today, counting the test-lease ones and a lease's cleanup, and the next one added next year would leave its change unannounced. The comparison can't miss one.

Bun's refresh loop then waits for whichever comes first:

```rust
async fn next_security_refresh(
    ticker: &mut tokio::time::Interval,
    token_updates: &mut tokio::sync::watch::Receiver<Vec<ApiToken>>,
) {
    tokio::select! {
        _ = ticker.tick() => {}
        Ok(()) = token_updates.changed() => {}
    }
}
```

The `Ok(())` pattern matters. `changed()` returns an error once the sender is gone, and it returns it at once, every time. In `select!`, a branch whose result doesn't match its pattern is disabled for that call, and the other branches carry on. So a closed channel leaves the loop on its five-second tick, instead of spinning through refreshes as fast as the CPU allows. The test drives this with paused time: a change wakes the loop with no time passed, the next wait takes exactly one interval, and after the sender is dropped the one after that does too.

The tick stays for what the replica doesn't announce. A node with no Raft seat reads the leader's view, and the CRL and trust set still ride the same tick. With the fix, the same timing shows a fresh token accepted on both followers within milliseconds of the leader. It closes the revoke gap on every other node too. A revoked token used to keep working on them for up to five seconds after `relish token revoke` said it was gone.

### Cut off, not invalid

The refresh fixed the healthy followers. It couldn't fix the partitioned one, and the 0.3.6 benchmark pass showed what that costs (#2822). The gym cuts one voter off from the council with Smoker's council partition, then creates the solver's token. Raft traffic to the cut-off node is blocked, but its API still answers. So `relish agent context`, which asks every node directly with the solver's token, got `401 invalid token` from that node, thirteen times over. No relay was involved: the 401 came from the cut-off node itself, because its token list stopped at the moment of the cut. A 401 says "your credential is wrong". The credential was fine; the node just couldn't know about it.

We didn't make the node ask the leader about tokens it doesn't know. It can't reach the leader, which is the whole problem, and a round trip on every unknown bearer would hand anyone with a bad token a cheap way to make the API do work. The node already knows when it has lost touch, so it says that instead. `authenticate` used to return `(StatusCode, String)` straight away, which threw away *why* it refused. Now it keeps the reason in a small enum until the middleware decides what to answer:

```rust
enum TokenRefusal {
    Invalid,  // not shaped like a token, or a reserved name
    Unknown,  // shaped like one, and not in this node's list
    Expired,
    Rotated,
}
```

Only `Unknown` depends on the list being current. A malformed bearer, an expired token and a rotated-out secret get the same 401 whatever the council does, so they keep it. For `Unknown`, the middleware asks the node's council seat:

```rust
fn refuse_token(state: &AuthState, refusal: TokenRefusal) -> Response {
    if refusal == TokenRefusal::Unknown
        && let Some(council) = &state.council
        && let Some(silent_for) = council.out_of_touch_for()
    {
        let mut response = (StatusCode::SERVICE_UNAVAILABLE, OUT_OF_TOUCH_MESSAGE).into_response();
        response.extensions_mut().insert(RefusalReason::Unverifiable);
        response.extensions_mut().insert(CouncilSilence(silent_for));
        return response;
    }
    refusal.response().into_response()
}
```

That's the let chain again, three conditions deep. The second binds `council` and the third uses it, and the body runs only if all three hold. The function is synchronous: `out_of_touch_for` reads only `watch` channels, so an unknown bearer never waits on a lock.

The message is a fixed string. An early version said how many seconds the node had been cut off, and a security review pointed out that this told an unauthenticated caller the partition's timing. The duration goes into the response's *extensions* instead: a typed map on every axum request and response, keyed by type, which middleware uses to pass values along without touching the body or the headers. The audit layer, which sits outside the auth layer, reads both values back. Before this change it recorded only 401s and 403s, so the first version's 503 left no record and slipped past the refusal limiter. Spraying guessed tokens at a cut-off node would have gone unaudited exactly when the cluster was degraded. Now `RefusalReason::is_refusal` counts the 503 when it carries `Unverifiable`, and the record says `unverifiable` with a `council_silence_seconds` detail. A 503 from a handler, such as a leader that can't prove it leads, carries no such marker and isn't counted as a refusal.

What does "out of touch" mean? For a follower or learner, it means no AppendEntries from a leader for two election timeouts, four seconds by default. Heartbeats are AppendEntries, and they come every 150 ms, so a healthy follower never gets close. The transport already noted the first AppendEntries for the return hold (Chapter 2), as a `watch::Sender<bool>`. Now it also keeps the time of the latest one:

```rust
self.latest.send_if_modified(|latest| {
    *latest = Instant::now();
    false
});
```

Returning `false` from `send_if_modified` stores the new value without waking anyone. Nothing waits on this time; the middleware reads it only when it has to refuse a token. So twenty heartbeats a second cost twenty stores and no wake-ups. The check takes no lock the state machine holds. Whether the node's tokens come from its own replica is read from the replica's published token list, the same `watch` the refresh waits on, so an unknown bearer never queues behind a long apply or a snapshot write. A leader is out of touch when its quorum hasn't answered for the same window (openraft's `millis_since_quorum_ack`). A node with no Raft seat gets its tokens from the leader's view, so it's out of touch once that copy is more than 15 seconds old, three missed fetches.

None of this accepts anything new. A token the list doesn't hold is refused either way; only the status and the reason change. What we kept, and want to be honest about, is the other side. A token the cut-off node's list *does* hold still works there, with no staleness bound. So a token revoked after the cut keeps working on that node until it rejoins. Refusing every token on a partitioned node would close that gap. It would also turn a network fault into an outage of every read on that node, which is when an operator most needs to read it.

`a_partitioned_node_says_it_cant_verify_a_token_created_since_the_cut` in `tests/suite/api_tokens.rs` is the gym scenario in miniature. It cuts the follower off with the in-memory router's `partition`, waits until the node says it's out of touch, creates a token on the leader, and checks for a 503 naming the partition from the follower, a 200 from the leader, and a 200 on the follower for the admin token it already held. We ran it before the middleware asked the council, and it failed with the 401 the gym saw. `an_invalid_token_is_still_a_401_where_the_node_can_tell` keeps us from overcorrecting: an unknown token on a node that's in touch, and a malformed one on a node that isn't, both stay 401. In `src/council/node.rs`, `a_follower_cut_off_from_the_council_says_it_is_out_of_touch` checks the signal on its own: the cut-off follower reports its silence once the window passes, and the leader, still answered by the third voter, doesn't. In `src/bun/api/audit_tests.rs`, `an_unverifiable_token_on_a_node_out_of_touch_is_audited` backdates a seatless node's leader view by a minute, then checks that the 503 writes an `unverifiable` record with the silence in it, and that a burst of thirty is limited like a burst of 401s. One older test changed its expectation: a revoked token on a lagging learner, two seconds after the cut, is now refused with 503 rather than 401. It's still refused. That node revoked the token itself, so it does know the token is gone, and a 401 would be more precise. A local list of tokens revoked through each node would fix that. We didn't add one, since the answer is still a refusal, and the message doesn't promise that a retry will work.

### A default lifetime, except for Admins

Until now a token without `--ttl-days` lived forever, and forever is the default people actually get. Deployer and ReadOnly tokens now get 90 days unless you pass `--ttl-days` or, deliberately, `--no-expiry`. The leader reads the default from its own `[security.tokens] default_ttl`, whichever node you asked.

Admin tokens are exempt, and the reason is the same trap the sweep avoids. If every Admin token expires, nobody can create the next one, and the bootstrap window doesn't reopen (the store isn't empty). A default lifetime on Admins would arm that trap for every cluster that forgot a calendar reminder. So Admins don't expire unless you say so, and `relish wtf` nags instead: it warns about an Admin token whose secret is more than 90 days old, and about any token that expires within 14 days. `relish token list` gives the 14-day warning too, on stderr so `-o json` stays parseable.

The config value is a string like `"90d"`, `"12h"` or `"none"`, and we wanted a bad one to fail when the node loads its config, not on the first `token create` a month later. Serde can do that with a newtype:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TokenTtl(pub Option<std::time::Duration>);

impl TryFrom<String> for TokenTtl {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> { /* "90d", "12h", "none" */ }
}
```

`try_from = "String"` tells serde to deserialise a plain `String` first and then call our `TryFrom` impl. Its `Err` becomes a deserialisation error that names the field, so `default_ttl = "90"` (no unit) stops the node at startup with a message saying what it expected. The rest of the code only ever sees a parsed `Option<Duration>`.

### A name isn't an identity

`[permission.<name>]` specs are keyed by token name, and that bit us in a quiet way. Revoke `ci` and create a new `ci`, and the new token silently picks up the old spec. Maybe that's what you meant. Maybe it's a different team's token that happens to share a name, now carrying permissions nobody chose for it.

We didn't change the key (specs are written by hand in TOML, and names are what people write). Instead `token create` refuses a name that has a spec and tells you how to proceed: remove or re-apply the spec, or pass `--inherit-permissions` to say "yes, that's what I want". Rotation doesn't ask, because rotation *is* the same token, and its spec following the name is the point.

## Enforcing what the tokens promise

Here's an uncomfortable truth about a lot of security code: the machinery to check a rule and the place where the rule actually gets checked are two different things, and it's easy to build the first and forget the second. A token can carry a role and a scope, the code to compare them can exist and be tested, and yet no handler ever calls it. The promise is on the label; nobody reads the label at the door.

That was Reliaburger's state for a while. Tokens had roles *and* scopes, `TokenScope::allows(app, namespace)` existed and passed its unit tests, and the middleware carried the scope into every request. But the handlers only ever checked the role. A CI token scoped to the `staging` namespace could stop your production database, because "may this caller deploy at all?" is a different question from "may this caller deploy *this*?", and only the first one was being asked.

Let's fix five of these enforcement gaps. They all share a shape: the check exists, we just have to *call* it, at the boundary, and prove with a test that the boundary now says no.

### Scopes, not just roles

A role answers "how much power does this token have?" — Admin, Deployer, or ReadOnly. A scope answers "over which apps and namespaces?". The two multiply. A Deployer scoped to namespace `payments` is a Deployer *there* and a nobody everywhere else.

The role check was already in every mutating handler. We add a scope check right after it:

```rust
pub fn authorize_scoped(
    ctx: Option<&AuthContext>,
    app: &str,
    namespace: &str,
) -> Result<(), Response> {
    let Some(ctx) = ctx else {
        return Ok(()); // pre-init: no tokens, no scope to enforce
    };
    if ctx.token_name == SYSTEM_PRINCIPAL {
        return Ok(()); // the service principal is confined elsewhere
    }
    let scope = TokenScope {
        apps: ctx.scoped_apps.clone(),
        namespaces: ctx.scoped_namespaces.clone(),
    };
    if scope.allows(app, namespace) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            format!("token scope does not allow {app} in namespace {namespace}"),
        )
            .into_response())
    }
}
```

Two bits of Rust worth naming for newcomers. `let Some(ctx) = ctx else { return Ok(()); };` is a **let-else**: bind `ctx` if the `Option` is `Some`, otherwise run the `else` block, which must diverge (here, return). It's the early-return idiom without a nested `if`. And `.into_response()` turns a `(StatusCode, String)` tuple into axum's `Response` type; axum knows how to render that tuple as an HTTP error, so we lean on it rather than hand-building a response.

An unscoped token (no `apps`, no `namespaces`) allows everything, so the common "one admin token for everything" case is untouched. A scoped one gets a 403 the moment it reaches outside its box. We call `authorize_scoped` in `apply`, `stop`, `exec`, `rollback`, and the snapshot mutations. For `apply`, which can carry many apps in one manifest, we check *every* app, so one out-of-scope entry rejects the whole request rather than being silently dropped:

```rust
for (app_name, spec) in &config.app {
    let namespace = spec.namespace.as_deref().unwrap_or("default");
    authorize_scoped(auth.as_deref(), app_name, namespace)?;
}
```

### The routes that were open by accident

Snapshot mutation used to ride on "any authenticated caller". So did app rollback. Both mutate real state, so both should want a Deployer plus a matching scope. The fix is one role check and one scope check per handler, and a matching update to the route matrix so the audit table and the handlers agree. If you're wondering why we keep a separate table when the checks live in the handlers: the table is the thing a reviewer can read in one sitting, and a test fails if a mounted route is missing from it. The handlers do the work; the table is how we *notice* when a handler forgot to.

### Reads leak too

Everything above is about *mutations*. Look back at that list: apply, stop, exec, rollback, snapshot mutations. Spot the pattern? Every single one changes something. Not one of them is a read.

That's not a coincidence, it's a bias. When you think "authorisation", you picture someone doing damage. So you guard the verbs that do damage and move on, and a later review finds that a token scoped to `team-a` can `GET /v1/logs/web/team-b` and read another tenant's logs, which routinely carry credentials, tokens and personal data. It can read their plaintext environment through the dashboard's env endpoint. Their status. Their metrics. Their deploy history. No admin mistake required, no privilege escalation, just a normal low-privilege token asking politely for someone else's data.

The fix per handler is the same two lines you've already seen. The interesting question is why the gap existed at all, and the answer is that "call `authorize_scoped` in every per-app handler" was a *convention*. Conventions are what you have instead of a rule. They hold right up until someone adds a handler on a Friday.

So we made it a rule the compiler's test harness enforces. If a route pattern names an app, its handler must call `authorize_scoped`:

```rust
for (path, handlers) in mounted_route_handlers(source) {
    if !path.contains("{app}") {
        continue;
    }
    for handler in handlers {
        let body = handler_body(source, &handler).expect("handler exists");
        if !body.contains("authorize_scoped") {
            unscoped.push(format!("{path} → {handler}"));
        }
    }
}
```

This reads the crate's own source with `include_str!`, which embeds a file's contents as a `&'static str` at compile time. The test is scanning text, not types, so it's a blunt instrument: it can't tell you the check is *correct*, only that it's *there*. That's still the difference between a rule and a hope. Add `/v1/logs/{app}/{namespace}` without a scope check and the suite goes red before review does.

One route wouldn't fit the pattern. `/v1/logs/sql` takes operator SQL and runs it over the whole `logs` table, so there's no app or namespace to check a scope against. We could try rewriting arbitrary SQL into a tenant-filtered query. Please don't: that way lies a bespoke SQL parser and a long tail of bypasses through subqueries and CTEs you didn't think of. A scoped token is refused outright and pointed at `/v1/logs/query/{app}/{namespace}`, which *can* filter. Unscoped tokens keep the endpoint they've always had.

`/v1/status` slipped past that test because its path names no app: it lists every instance on the node, and with `?cluster=true` every instance in the cluster. The handler took no `AuthContext` at all. Worse, the cluster view fans out to each peer using the node's own service token, which is unscoped, so a read-only token scoped to `team-a` got back everybody's instances from every node. Scoping the peer requests wouldn't help, because the peers see the service token, not the caller.

So the handler filters the merged list before replying, the same way `/v1/diagnostics/apps` already did:

```rust
let auth = auth.as_deref();
let visible = |app: &str, namespace: &str| authorize_scoped(auth, app, namespace).is_ok();
// ...
statuses.retain(|status| visible(&status.instance.app_name, &status.instance.namespace));
```

`visible` is a closure: an anonymous function written `|arguments| body`, much like a Python `lambda` or a Go function literal. It captures `auth` from the surrounding scope by reference, so both branches of the handler can share one rule. `Vec::retain` keeps only the elements for which the closure returns `true`, filtering in place without building a second vector. The regression serves one peer and one local agent, each with an instance in `team-a` and one in `team-b`, and checks that a `team-a` token sees only the two `team-a` instances.

The live event stream, `/v1/ws/events`, slipped past for the same reason. Its path names no app, the route matrix lets any token through, and the handler took no `AuthContext`, so a token scoped to `team-a` that `/v1/events` refused could open the WebSocket and watch every tenant's audit events arrive. Events can't be filtered the way instances are (an event about a node or the council belongs to no tenant), so the stream refuses a scoped token before the upgrade, as the listing does. A WebSocket route needs a real handshake in its test: `WebSocketUpgrade` is an extractor that rejects a hand-built request before the handler runs, so `scoped_token_is_refused_the_live_event_stream` binds a port and connects. `both_event_routes_refuse_scoped_tokens` adds the two handlers to the source checks, the same blunt instrument as above, pointed at routes the `{app}` scan can't see.

The deploy-history endpoint had a quieter version of the same bug. It filtered on the bare app name, and since instance identity gained namespaces (chapter 2), two apps called `web` can live in different namespaces quite happily. Filtering by name alone returned both. The namespace now rides in as a query parameter, and the handler filters and scope-checks on it.

### The registry didn't know what a namespace was

The route-matrix test only looks at the agent API. Pickle, the image registry from chapter 5, is a separate router on a separate port, and its authorisation stopped at the role: a Deployer may push, a ReadOnly token may pull. We found out what that meant while teaching the registry to accept `docker login` (chapter 5). A Deployer scoped to `team-a` could `docker push registry/team-b/web:v1` and overwrite another team's image, and it didn't matter whether the token came as a bearer or as a Basic password. The scope simply never came up.

Checking it needs something the registry didn't have: a way to get from a repository name to a namespace. OCI names are just slash-separated paths, so we picked the convention `/v1/build` already used for `pickle://` destinations: the first segment is the namespace and everything after the first `/` is the app. `team-a/web` is app `web` in `team-a`, and `team-a/web/debug` is app `web/debug`.

The interesting part is what to do with names that don't fit. `/v1/build` treated a bare `pickle://web:v1` as namespace `default`. That's a guess, and guessing is how scoped tokens end up with more than they were given: a token scoped to `default` would own every bare-named repository in the cluster, whoever pushed it. So for a scoped token, a name that doesn't place itself in a namespace is refused, and `/v1/build` now calls the same function, so the two ways of producing an image can't drift apart:

```rust
pub fn repository_namespace(repository: &str) -> Option<(&str, &str)> {
    let (namespace, app) = repository.split_once('/')?;
    let well_formed = repository
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if !well_formed || namespace == "cache" {
        return None;
    }
    Some((namespace, app))
}
```

`split_once('/')` returns an `Option` holding the text either side of the first `/`, and the `?` after it works on `Option` exactly as it does on `Result`: no slash, and the function returns `None` on the spot. The return type `Option<(&str, &str)>` hands back two borrowed slices of the caller's string rather than two new `String`s. Rust's lifetime elision rules tie them to `repository`, the only borrowed input, so the compiler knows they can't outlive it. `cache/` is the pull-through cache's reserved prefix, and nobody should be able to claim it by being scoped to a namespace called `cache`.

The decision itself is short. Anyone who isn't scoped passes (the anonymous standalone bootstrap, the service token that replication and the build runner use, and every unscoped token), so none of the internal callers had to change:

```rust
let Some(principal) = principal.filter(|principal| is_scoped(Some(principal))) else {
    return Ok(());
};
if access == RepositoryAccess::WriteBlob && BLOB_ONLY_REPOSITORIES.contains(&repository) {
    return Ok(());
}
let Some((namespace, app)) = repository_namespace(repository) else {
    return Err(ScopeDenied::OutsideConvention { repository: repository.to_string() });
};
```

`Option::filter` keeps the value only if the closure says yes, so `principal` survives the `let-else` only when there's a scope to enforce. The one exception, `BLOB_ONLY_REPOSITORIES`, exists because `relish` uploads two things before the API route that uses them checks the caller: `relish build` sends the source tarball to `_buildcontext`, and `relish upgrade` sends the new binary to `reliaburger-bun`. Those uploads are bare, content-addressed blobs. No manifest, no tag, so they grant nothing, and the exception is for `WriteBlob` only.

Reads got the same rule, for the same reason `/v1/status` did: a token scoped to `team-a` shouldn't be able to pull `team-b`'s images any more than read its logs. Blobs made that harder than it looks. Pickle stores each blob once, by digest, and the blob routes never looked at the repository in the URL, so `GET /v2/team-a/web/blobs/<a team-b layer>` would have handed over the layer through an in-scope name. For a scoped reader the handler now checks that the named repository's catalogue actually references the digest. We left blob `HEAD` alone: a push asks it before every upload, and it only reveals whether a digest exists. `/v1/images` gets the `retain` treatment from the previous section.

One case has no scope to apply. On the loopback listener reads are open to anyone, and a scoped token that gets refused could just be left off the request. We check it only where reads need a principal in the first place.

Scopes weren't the only thing the registry forgot. A `[permission]` block narrows one token to named actions on named apps, and `/v1/build` already treated pushing an image as a `deploy` of its app. The registry port didn't read the blocks at all, so a Deployer token whose block allowed only `logs` could still `docker push` over any repository its scope reached (#2398). Chapter 5 has the fix: the write gate now holds a push to the same `deploy` rule, so `relish build` and `docker push` agree again. The fix read the blocks from the node's replica, and that turned up one more hole: a node with no Raft seat has an empty replica, so neither its API nor its registry saw any block at all (#2538). Chapter 4's "Tokens for a node with no seat" has how the leader's security view now carries the blocks.

### Fail closed, not open

A brand-new cluster has no tokens yet. The middleware treats an empty token store as a bootstrap window and lets everything through, because the operator needs *some* way to create the first token before any token exists. On loopback that's fine: you're the only one who can reach it. Bind that same token-less API to a routable address, though, and you've published an unauthenticated control plane to everyone who can route a packet to it.

So we refuse that combination before building any subsystems:

```rust
fn refuse_open_non_loopback_bind(listen: &str) -> anyhow::Result<()> {
    let address = listen
        .parse::<std::net::SocketAddr>()
        .map_err(|_| anyhow::anyhow!(
            "bootstrap requires an IP-literal loopback address"
        ))?;
    if address.ip().is_loopback() {
        return Ok(());
    }
    anyhow::bail!("bootstrap requires an IP-literal loopback address")
}
```

Why reject `localhost` too? We could resolve it, check that the answer is loopback, then ask Tokio to resolve it again during bind. Those are two separate lookups. If the answer changes between them, we checked one address and listened on another (a time-of-check/time-of-use bug). Requiring `127.0.0.1:9117` or `[::1]:9117` is less magical and actually proves what we need.

The first implementation still had a hole. Cluster mode created a token store, so this check ran. Standalone mode passed `None`; the router quietly replaced that with a new empty store, while the listener code interpreted `None` as “nothing to check”. In other words, the router was wide open precisely when the guard looked away. Bun now constructs one token store in every mode. Standalone mode has no council state to load, so it checks the literal-loopback rule immediately after parsing configuration, before runtime, storage or observability startup. Cluster mode fills the same store from Raft, then checks it before bind.

The recovery path is in the error itself, because a fail-closed check that leaves the operator guessing is a support ticket waiting to happen. Bootstrap an authenticated cluster on loopback, mint the first admin token, then restart wherever you meant to listen. Once a token exists the bootstrap window is closed and normal auth applies, so a non-loopback cluster bind can proceed.

### A shared Admin token is a lateral-movement risk

Nodes talk to each other. Batch work fans out, builds delegate, reports flow back to the leader. To authenticate those calls, every node derives the same *service token* from the cluster master key and presents it to its peers, which accept it as a special `__system` principal.

Convenient. Also dangerous, if we're not careful. The service token maps to Admin, and it sits on every node's disk. Steal it off the least-hardened node in the fleet and, if `__system` is Admin *everywhere*, you can mint fresh user tokens and rotate the cluster's secret keys from that one foothold. That's textbook lateral movement: one compromised node becomes cluster-wide control.

The fix isn't to weaken the node-to-node routes — those still need the service token to work. It's to stop `__system` from reaching the *user-management* routes it never legitimately calls. We split the authorisation helper in two. Node-to-node and node-reachable routes keep the old `authorize`, which still accepts `__system`. The genuinely operator-only routes (token create/list/revoke, secret rotate, image signing, chaos, fault) switch to `authorize_user`, which is `authorize` plus one guard:

```rust
pub fn authorize_user(ctx: Option<&AuthContext>, required: ApiRole) -> Result<(), Response> {
    if let Some(ctx) = ctx
        && ctx.token_name == SYSTEM_PRINCIPAL
    {
        return Err((
            StatusCode::FORBIDDEN,
            "the internal service principal may not call user-management routes",
        )
            .into_response());
    }
    authorize(ctx, required)
}
```

Now a stolen service token can still do a node's job (that's unavoidable — the node has to do its job) but can't mint credentials or touch key material. The blast radius of one compromised node shrinks from "the whole cluster" to "one node's workloads".

### A cookie is not a node

The service token has one more way out, and it's through the dashboard. `POST /ui/session` swaps a token for a browser cookie, and it accepts the service token too, so an operator on a node can paste it in and look around. The session it makes is read-only, like every session: the middleware builds its `AuthContext` with role `ReadOnly` and a principal id of `session:__system`. But it keeps the token's *name*, `__system`, and `require_system`, the gate on every node-to-node route, compared only the name:

```rust
match ctx {
    Some(ctx) if ctx.token_name == SYSTEM_PRINCIPAL => Ok(()),
    _ => Err(/* 403 */),
}
```

So that "read-only" cookie could post to `/v1/batch/run` and run any job on a node, start a privileged Buildah build through `/v1/build/run`, reserve chaos experiments and renew node certificates. One cross-site scripting bug in the dashboard, or one cookie lifted off a laptop, and the documented rule that a stolen cookie "can read the dashboard but never mutate" was simply false.

The fix is one more comparison, given a name so nobody has to remember it:

```rust
pub fn is_system_principal(ctx: &AuthContext) -> bool {
    ctx.token_name == SYSTEM_PRINCIPAL && ctx.principal_id == SYSTEM_PRINCIPAL
}
```

Only a bearer that matched the service token gets both fields. A session's principal id always starts `session:`, so it can never pass, whatever token it came from. The token-list handler already had exactly this check inline; now both use the helper. The regression, `require_system_refuses_a_session_made_from_the_service_token`, builds the session context with the middleware's own function rather than by hand, so a later change to what a session looks like can't quietly make the test pass. `service_token_cookie_cannot_run_a_batch_on_a_node` in the integration suite does the whole thing from the outside: log in with the service token, take the cookie, post the leader's task sync, get a 403, and check the agent never heard about it.

### Every row, every caller

How did that survive the route matrix? Because the matrix's principal column was documentation. We had tests that every mounted route has a row, that every per-app route checks scope, and that every permission-gated route names its action. None of them sent a request as somebody too small and checked the door shut.

`every_route_refuses_callers_below_its_principal` does. It walks every row of `ROUTE_MATRIX` and plays seven callers against it: a read-only token, a user's dashboard session, a service-token session, a Deployer token scoped to some other namespace, a plain Deployer, an Admin and the system principal. Each caller has a rank (any token, Deployer, Admin, System), and every caller ranked below the row must get a 401 or 403. Then a second router, this time with a real token in its store, takes a request with no credentials at all for each row: everything but the `Public` rows must get the middleware's own 401, and the `Public` rows must not.

Put the old `require_system` back and it fails on five routes, one line each for the service-token session. It also catches two rows that had been wrong all along, in opposite directions. The GitOps webhook was listed as needing a token, but it's mounted public, because GitHub signs the body and never sends a bearer. `/v1/placements/{node_id}` was listed as open to any token, while its handler wants the service token. So the test checks the open rows from the other side too: a read-only token must get *in* to every `AnyToken` route.

One thing about axum made this harder than a loop. A handler's arguments are extractors, and they all run before the body does: `Json<RenewalRequest>` rejects a request that doesn't parse with a 415 or a 422, before the handler gets to ask who's calling. Send junk to `/v1/cluster/renew` as a read-only token and you learn nothing about its gate. So the probe carries a real body for each route that parses one first. For a dozen node-to-node routes whose message types are elaborate (a CSR, a Raft proposal), the test records them as unreached, compares that list against an exact expected set, and leaves them to a static check, `every_system_route_requires_the_system_principal`, which reads each handler's source and insists it calls `require_system`. If a route leaves the unreached list, the assertion says so, and somebody gets to delete a line.

### Every row, every wrong caller, and nothing moved

That test answers "is the door shut?" for a caller too small for the row. 1.0 promises something wider: nothing changes without a valid token. Two things were still missing. The callers were contexts we injected past the token check, so a bug in how a token is read couldn't show. And a 403 only tells you what the handler said. A handler can write first and refuse second, and the status looks exactly the same.

`every_route_refuses_every_wrong_caller_and_changes_nothing`, in `src/bun/api/refusal_tests.rs`, closes both. It mints real tokens with `create_token`, puts them in the council and in the auth layer's list, and sends each in an `Authorization` header through the real middleware. There are sixteen wrong callers: no token, a string that isn't a token, a token nobody issued, an expired Admin token, one revoked through the API, the old secret of a rotated token after its grace period, an Admin token scoped to another namespace, a read-only token scoped to one app there (which is what a workload's own identity token amounts to), two neighbours (a Deployer scoped to one *other* app in the same namespace, with and without a namespace scope, because a check that honours namespaces and forgets apps looks fine to everyone from outside the namespace), a Deployer on an Admin row, a read-only token, an agent's token, a node's certificate with no token, a person's Admin token on a node's row, and another cluster's node certificate with that cluster's service token.

What should each of them get? The matrix already knows, so the test derives it from the row:

```rust
fn expectation(route: &Route, kind: CallerKind) -> Expectation {
    // ...
    match kind {
        NoToken | Nonsense | NeverIssued | Expired | Revoked | RotatedOut
        | NodeCertificateAlone => unauthorized,
        OtherNamespace if changes || node_only => forbidden,
        OtherNamespace => Answers,
        ReadOnly if changes || node_only => forbidden,
        ReadOnly => Answers,
        Agent if AGENT_MAY_CALL.contains(&(route.method, route.path)) => MayPropose,
        Agent if changes || node_only => forbidden,
        // ...
    }
}
```

Two bits of Rust are doing the work. The `|` between patterns means "any of these", as in a C `switch` with several `case` labels on one body. The `if` after a pattern is a *match guard*: the arm is taken only when the pattern matches and the condition holds, and otherwise the `match` carries on down the arms. So `OtherNamespace if changes || node_only` and the plain `OtherNamespace` below it read as an if and its else. The compiler still insists every `CallerKind` ends up somewhere, which is why a new caller can't be added without saying what it expects.

There's no list of routes in the test. A route mounted tomorrow is called by all sixteen the same day, because `matrix_covers_every_mounted_route` makes it a row and the loop walks the rows.

Now for "nothing changed". Before and after every call the test takes a snapshot: the council's whole `DesiredState` turned into a `serde_json::Value`, the auth layer's token list, the agent's instance records, and a count of the commands the API sent the agent that do more than read. Comparing two `Value`s is one `==`, and when they differ the test walks the top-level keys to say which section moved, so a failure reads `POST /v1/nodes/{node}/cordon as ReadOnly: 200 OK, and it changed ["council.cordons", "council.last_applied_log"]`. That last key earns its place. The state machine records the id of the last Raft entry it applied, so any committed write shows up there, including one to a section nobody thought to look at. The agent's count comes from a small task sitting between the router and a real `BunAgent` on the mock runtime. It passes every command on and counts the ones that aren't in a list of known reads. The list is an allow-list on purpose: a command added next month counts as acting until somebody says it only reads.

A refusal proves little if the request was never going to work. Send `not json` to a handler that parses before it authorises and you get a 400 for everyone, which tells you nothing about the gate. The same goes for a row that names an object: ask to cancel deploy operation 7 when there is no operation 7 and everybody with the role gets a 404, whatever their scope. So the harness seeds the objects, including a deployment that waits for a job nothing here runs, which keeps it in flight for the cancel row, and that job's run with its outcome on one node recorded as unknown, which is the only kind of run a replay accepts. Each row also gets the body its own caller would send, and once all the refusals are done that caller sends the same request to a second cluster that started the same. It must get past the access checks. Where it can't then succeed, because the in-process cluster has no upgrade manager, say, or no move with that id, a table called `CONTROL_STOPS` holds the row, the exact status and the reason, and the test fails if a row joins or leaves that set without the table saying so. The same goes for the few combinations whose status can't be asserted at all (`EXCEPTIONS`): an entry naming a row the matrix no longer has fails, and so does one that turns out to be refused after all. A skip list that can go stale is just a slower way of not testing something.

A status can lie, too. Plenty of checks answer 403 after the access check has passed: a node asking the registry about something that isn't its own gets one, and so does anyone reading a test lease they don't hold. A 403 like that says nothing about who may call the row. The test therefore reads the refusal: a 401 has to carry one of the middleware's four messages, and a 403 one of a short list of texts that only an access check writes (`ACCESS_REFUSALS`). Where the row's own caller stops at the same status as a wrong caller, the two bodies must differ.

Reads needed something else again, because "answers" is not the same as "answers safely". A scoped token is allowed to call `GET /v1/status`. What it mustn't get back is another tenant's apps. So everything the harness seeds in `default` carries the string `p9-default-marker` somewhere (an app's name, its image, an environment value, a proposal's reason, a fault's reason, an image's repository, a firing alert's series), and a table, `SCOPED_READS`, has one entry for every row any token may read: it refuses a scoped token, or it filters, or it shows nothing that belongs to a tenant, or the test can't tell. Each entry is enforced. A refusal must be a 403, and any answer at all to a token scoped elsewhere must not contain the marker. "Filters" has to be earned row by row: the unscoped reader's answer to the same request must succeed and contain the marker, or there was nothing to filter and the row drops to "can't tell". An answer that doesn't end within a second fails too, unless the row is listed as a stream, because a body we didn't finish reading is not a body without the marker. The table is honest about its blind spots. A fourth kind of entry, `NotSeeded`, says the harness holds nothing that row would show, so the check has nothing to find there yet. That's kept apart from "shows no tenant's data", which is a claim somebody read the handler to make.

Seeding a row is how it leaves that fourth kind, and two of them took some care. `GET /v1/resolve` lists services, and a service needs a port. Give an app in the harness a port and Bun starts probing it, and on a mock runtime nothing listens, so the instance records drift while the test is comparing them. The way round is what a real node already does for services on *other* nodes: the leader sends it a catalogue, and the agent lays that over its own map. The harness sends one `SyncClusterCatalog` saying `api` serves from another node behind an ingress host, and both the resolve rows and `GET /v1/routes` have something to filter with no local port at all. The second wrinkle is that a service that isn't found is answered with the name that was asked for. Ask for a service called after the marker and every refusal would contain it. So the marker sits in the node the backend runs on, which only a caller who may see the service is told. Volumes looked like a third: only runc makes them. But `GET /v1/volumes` never asks the runtime. It reads a directory and the small record beside each volume, so the harness makes one directory with one record and the row has something to filter. One row stays unseeded for an honest reason. Fault attempts are a job's tasks while they run, and this node has no task executor. A small test of its own asks a node that has one, with an attempt listed on it by hand, and checks the same two things: the unscoped reader sees it and the scoped callers don't. A hand-made volume and a hand-listed attempt are stand-ins, so the Linux suite has the real pair: `tests/runc_scoped_reads.rs` starts a one-node cluster on runc, runs an app with a volume and a job that sleeps, and asks both reads as an unscoped reader and as one scoped to another namespace.

A refusal can leak as well. "Your token's scope does not allow `billing-export` in namespace `finance`" is a 403, and it has just told you what the thing you asked for by number is called. So the test searches the refusals a scoped token gets for the marker too. The rows it doesn't search yet are in a table of their own, `REFUSALS_NOT_SEARCHED`: their 403 names another tenant's object, which is [#3463](https://github.com/reliaburger/reliaburger/issues/3463).

All of that asks one node, and that node is the leader, which holds everything. Most nodes in a real cluster don't. A node past the council's size has a council member that was never initialised, so its copy of the state is empty, and whatever it knows about `default` it has to ask the leader for. It asks with the cluster's service token, and the leader answers a node whole, because a node may read everything. So who filters for the person who asked? The node they asked. `GET /v1/moves` forgot: the leader filtered its own answer, a worker passed the leader's on untouched, and a scoped token could read every app's moves through any node but the leader ([#3461](https://github.com/reliaburger/reliaburger/issues/3461)). The matrix test above was green the whole time. It only ever asked the leader.

`a_node_outside_the_council_filters_scoped_reads_as_the_leader_does` adds that second node: an uninitialised council member, a gossip directory that names the leader, a membership table with both nodes, the same tokens, and an agent that runs nothing. Every row of `SCOPED_READS` goes to it, as the unscoped reader and as the four scoped callers, and no answer to a scoped caller may contain the marker, whatever its status. Both nodes are compared before and after each call.

"No marker" is cheap to pass when there's nothing to show, and a worker often has nothing. Ask it for `GET /v1/status` and it lists its own instances, which is none. So the test needs to know, row by row, whether the worker actually fetched something it then had to trim. It finds out by counting. The worker doesn't get the leader's real port. It gets a second listener on the same router, behind one more layer:

```rust
let (counting, service_token) = (asked.clone(), cluster.node.bearer.clone());
cluster.router.clone().layer(axum::middleware::from_fn(
    move |request: axum::extract::Request, next: axum::middleware::Next| {
        let bearer = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let counter = if bearer.is_some() && bearer == service_token.as_deref() {
            &counting.as_the_node
        } else {
            &counting.as_the_caller
        };
        counter.fetch_add(1, Ordering::SeqCst);
        next.run(request)
    },
))
```

`from_fn` turns a closure into a middleware layer. The closure is `move`, so it owns its copies of the counters and the token, and it has to: axum calls it again for every request, long after the function that built it has returned. The counters are `Arc<AtomicU64>`, which is why cloning `asked` gives the closure the *same* two numbers the test reads afterwards, and why adding to one needs no lock. `as_deref()` turns the `Option<String>` we hold into the `Option<&str>` we pulled out of the header, so the two compare without allocating.

Two counts and the reader's answer sort every filtering row into one of four kinds:

```rust
enum Through {
    FiltersTheLeadersAnswer,
    LeaderFilters,
    ThisNodeOnly,
    Unanswered(u16),
}
```

`FiltersTheLeadersAnswer` is the case the bug lived in: the worker asked as itself, for the reader and for every scoped caller, and the reader's answer came back with the marker in it while the scoped ones didn't. That shows a filter on the worker. `LeaderFilters` means the worker passed the caller's own credential on, which `GET /v1/acme` does, so the leader did the trimming. `ThisNodeOnly` means the worker asked nobody and had nothing to show, and `Unanswered` that it couldn't answer at all. Those last two prove nothing, and the table says so for each row. A table, `THROUGH_THE_WORKER`, names the kind for every filtering row, and the test fails when what happened disagrees with it. Today twelve requests show the worker filtering and one the leader; twenty-seven show nothing, and [docs/testing.md](../testing.md#through-a-node-outside-the-council) lists them by name.

Three of those twelve aren't rows of their own. `GET /v1/status`, `GET /v1/top` and `GET /v1/fault` answer for one node unless you add `?cluster=true`, and then the node asks every other node, again with its own token. The plain request is `ThisNodeOnly` through a worker and the `?cluster=true` one is a relay, so the worker test sends both.

There's a third kind of node, and it sits between the two: a follower with a seat on the council. Raft keeps its copy of the state current, so it answers most reads from that copy, and a fifth kind joins the enum for it, `FiltersWhatItHolds`. `a_follower_filters_scoped_reads_as_the_leader_does` starts the same cluster on three voters and asks the second one. Sixteen of the worker's twenty-seven blanks fill in. Eleven rows stay shown at the leader only: ten that read a node's own agent, disk or metrics, which this follower has nothing in, and `GET /v1/images`, which a follower can't answer at all.

Building that cluster turned up a small trap. The test waited for the follower to catch up by comparing the two nodes' state as JSON, and waited for ever. The two copies held the same apps in a different order: a `HashMap` iterates in an order that depends on its own random seed, so two maps with equal contents serialise differently. (Go programmers know this one; Go randomises map order on purpose.) Comparing one node with itself a moment later is fine, which is why the snapshots never tripped over it. Across nodes the test compares the id of the last Raft entry each has applied instead.

A follower can't write, so a write it's asked for goes to the leader, and here the bug to fear is the mirror image of the moves one. Pass a request on with the *caller's* credential and the leader refuses a wrong caller exactly as before. Pass it on with the follower's own token and the leader does whatever was asked, for anyone. `a_follower_passes_no_wrong_callers_request_on_as_itself` sends the follower every row above `AnyToken` as every caller that must be refused, and the counting layer, which now also keeps the method and path of each request sent as the node, has to stay at zero. The answer mustn't be a success and neither node may change. Then each row's own caller sends the same request, and the test records which rows make the follower ask as itself even so. There are seven today, and what each sends is a read: the snapshot writes and the volume removal ask the leader which apps it wants running, a fault asks where the target's instances are, a build asks what the cluster can build, and the token list asks for the leader's. The table pins the rows and the requests, and the test fails if anything sent as the follower is not a `GET`, so an eighth can't appear unread.

An agent's token gets a third kind of expectation. On the rows it proposes and takes leases through, it must not be turned away for being an agent, and afterwards everything but the proposals and the agent leases must be as it was. That is chapter 19's rule, that an agent proposes and never acts, as a comparison: the agent's proposal to scale `api` is sitting in the council, and `api` still has one replica.

The second test, `a_proposal_changes_nothing_until_a_person_or_a_policy_approves_it`, then leans on the same snapshot for the five ways an approval could go wrong: the author approves, the approver's token expires between reading the proposal and approving it (the test mints a token with two seconds to live and waits), a person changes the app in between, somebody approves twice, and an agent asks an approve policy for one replica more than it allows. After each one, only the proposal's own bookkeeping may differ. The last case ends with the agent asking for exactly what the policy allows and getting it at once, so the waiting before it was about the request and not a policy that never fires.

A table of known gaps needs the same discipline as a skip list. Seven writes read a header that asks to break somebody else's lease, and a Deployer scoped to one app can use it to take over a lease on the whole namespace, which the route made for breaking leases refuses it ([#3469](https://github.com/reliaburger/reliaburger/issues/3469)). The test lists the seven and fails if the list and what happened disagree, in either direction, so the day the fix lands the test says so. Getting all seven onto the list took seeding. A release stops early when the app has no owner and a rollback when there's no earlier version, and a write that stops before the lease says nothing about the lease. So the caller's token owns the app and the node's deploy history holds an older version.

Does the test itself work? We took one check out to see. With `authorize_cluster_admin` removed from the cordon handler it fails on that row, once for each caller the check had been stopping, with the status and the changed sections. Scope the other namespace's token to `default` instead, and the marker check fails on every row that filters. For the worker test we put the moves bug back: return the leader's answer from the forwarded branch of `moves_handler` without `scope_moves`, and `GET /v1/moves` fails four times, once for each scoped caller, quoting the seeded move. The printed counts (routes, callers, combinations, exceptions by reason) go into the 1.0 torture report, and [docs/testing.md](../testing.md#every-route-every-wrong-caller) says how to read them and what to add for a new route.

### A block means what it says

The manual says a `[permission]` block limits a token to what it lists. Four kinds of route didn't ask the block anything. A Deployer token whose block granted only `logs` on `db` could still restore an old snapshot over `db`'s volume, or delete its snapshots, because the snapshot handlers checked the role and the scope and stopped. Builds, fault injection and test leases had the same gap.

We could have documented the exceptions. We gated them instead (decision D5 in the [0.2.0 audit](https://github.com/reliaburger/reliaburger/issues/674)). Snapshot create, restore and delete and `POST /v1/build` need `deploy` on the app; for a build, that's the app the destination repository names, through the same `repository_namespace` the registry uses, and a destination that names no namespace needs `deploy` across the whole cluster. Test leases need `admin` across the cluster. Faults got an action of their own, `PermissionAction::Fault`, written `fault` in a block, because "may break this app on purpose" is a different grant from "may deploy it". Adding a variant to the enum is a one-line change, and the compiler then points at every `match` that has to say how the new action is spelled.

Faults are the interesting one, because not every fault names an app. A workload fault names its target service in the request body, so the check is `fault` on that service. A node drain names a node, which belongs to no tenant, so it needs `fault` everywhere. Clearing a fault by id is worse: the request is just `DELETE /v1/fault/7`. The handler asks the agent for its fault list, finds fault 7, and judges the caller against whatever that fault targets. It only does the lookup for a caller with a scope or a block; everyone else is governed by their role, as before.

The matrix rows changed to match (`App(DEPLOY)` on the snapshot routes, `Body(FAULT)` on the fault routes, `Cluster(ADMIN)` on the lease routes), so `every_gated_route_checks_its_permission_action` now holds these handlers to the action too. That static check used to pair a path with every handler mounted on it, whatever the method, so `GET /v1/snapshots/...` (the list) was being blamed for not checking `deploy`. It now reads the method off each `get(...)` or `post(...)` call. The behaviour tests (`logs_only_block_cannot_create_restore_or_delete_snapshots`, `logs_only_block_cannot_submit_a_build`, `fault_needs_the_fault_permission_action`, `test_leases_need_admin_permission`) check the response says *which* grant was missing, because a later check (the cluster's test policy, an agent that isn't there) can also answer 403, and a test that accepts any 403 can't tell the two apart.

Reads had a version of the same problem. Every container gets a JWT, and the manual calls it confined to the workload's own app and namespace. But `/v1/resolve`, `/v1/routes`, `/v1/fault` and `/v1/build/{id}` took no auth context at all, so one compromised container could list every service VIP, every ingress route and every fault in the cluster. They now filter like `/v1/status` does, with `authorize_scoped(...).is_ok()` in a `filter`. That needed a namespace on two wire types that only carried an app name (`RouteInfo` and `FaultSummary`), and a destination repository on each build record. `GET /v1/fault?cluster=true` refuses a scoped caller outright, as the events listing does, because node faults belong to no tenant. The legacy batch status branch got the scope check its task-array neighbour already had.

Three smaller holes went in the same change. The node relay forwards only an allowlist of paths, but it built a URL from the path, and a URL resolves `..` away: `v1/exec/../apply` matched the exec rule and left as `POST /v1/apply`. The target re-authorised, so it wasn't an escalation, but an allowlist you can walk around isn't one. The relay first refused any `.` or `..` segment, percent-encoded or not, and that turned out to be checking the wrong thing; the next section says why. The CLI had the same blind spot from the other side until 0.3.0: `BunClient` put app and namespace names into its paths as typed, so `relish stop ../delete/web` sent `POST /v1/delete/web/default`, and `--namespace 'default?force=true'` added a query parameter. The token's own rights still bounded what happened, but a script or an agent passing a name it read somewhere could be steered. Every such path is now built by `app_path`, which checks each name against the config's own grammar (a lowercase DNS label) and refuses anything else with `RelishError::InvalidName` before a request goes out. A name that passes needs no escaping. Free text that does go in a path, a snapshot's name, is percent-encoded byte by byte, and `.` and `..` are refused outright, because a URL parser resolves `%2e%2e` as a dot segment too. The session cookie gets `Secure` when the API serves TLS, which the handler learns from the `TlsTransport` extension the TLS listener puts on every request. And the registry, which used to fall back to plaintext when its TLS configuration failed to build, now fails to start, as the API always did.

### Build the path the peer will see

That dot-segment check looked at the string the relay was handed. What the peer answers is the path in the URL the relay builds, and a URL parser does more to a string than resolve `..`. The [WHATWG URL Standard](https://url.spec.whatwg.org/#path-state), which the [`url`](https://docs.rs/url) crate under reqwest follows, reads `\` as `/` in an `http` or `https` URL, and it drops every tab and newline before it parses at all. So a segment written `..%5C..%5Cstatus` decodes to one segment, `..\..\status`, which matches no dot rule, and the URL turns it into three levels, two of them `..`. A segment `.%09.` decodes to `.`, a tab, `.`, and the parser hands back `..`. Checking a string and then letting a parser reshape it isn't a check on what gets sent.

Two changes close the gap, and they go further than the relay, because every node that forwards a request formats the caller's values into a peer URL: the lease id in a test-lease read, an app and namespace in a stop, a policy name in a delete.

First, a peer path is never formatted any more. `cluster::http::peer_path` takes the path's segments and encodes each one on its own:

```rust
pub fn peer_path<S: AsRef<str>>(segments: &[S]) -> Result<String, PeerPathError> {
    for segment in segments {
        let segment = segment.as_ref();
        if segment.is_empty() {
            return Err(PeerPathError::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(PeerPathError::DotSegment(segment.to_string()));
        }
        if segment.chars().any(char::is_control) {
            return Err(PeerPathError::ControlCharacter(segment.to_string()));
        }
    }
    let mut url = url::Url::parse(ENCODING_BASE).map_err(|_| PeerPathError::Encoder)?;
    url.path_segments_mut()
        .map_err(|()| PeerPathError::Encoder)?
        .pop_if_empty()
        .extend(segments);
    Ok(url.path().to_string())
}
```

`S: AsRef<str>` is a generic bound: `S` can be any type that lends out a `&str`, so one function takes `["v1", "test", "leases", id]` whether `id` is a `&str` or a `String`. `path_segments_mut()` is the `url` crate's way to add segments to an existing URL: it percent-encodes `/`, `\`, `%`, `?` and `#` inside each one, so a segment stays one segment. It does two things quietly that we can't allow, though. It skips a `.` or `..` segment instead of adding it, and the parser underneath drops tabs and newlines. Skipping a segment changes the path as surely as resolving one, so `peer_path` refuses dot segments and every control character before the encoder sees them. The `Encoder` variant is there because `Url::parse` and `path_segments_mut` both return a `Result`, and the project doesn't `unwrap` in library code; a constant `http://` base never fails either.

Every forward that carries a caller's value now goes through it: the lease reads, renewals and releases, app stops and deletes, job disables, deploy cancels, policy deletes, the cross-node log follow, the deploy-history fan-out and the snapshot forward. A value that can't be a segment gets a 400 at the first node, and nothing is sent.

Second, the relay checks its allowlist against the path it built, not the one it was given. `relay_peer_path` splits the decoded path on `/`, runs the segments through `peer_path`, and passes only a path that came back unchanged: one that needed no encoding at all. App names, namespaces and the allowlisted routes are plain text, so nothing the relay serves needs a `%`, and a path that would need one is refused rather than rewritten. `Option::then_some` keeps the end tidy: `allowed.then_some(peer_path)` is `Some(peer_path)` when `allowed` is true and `None` otherwise.

The tests come in three layers. `peer_path`'s own unit tests feed it backslashes, slashes, percent signs, tabs, newlines, NUL and a C1 control character, and one parses the result again with the scheme and authority to show the segment count survives. `relay_refuses_backslashes_in_a_segment` and its neighbours hold the allowlist to the built path. And `the_relay_refuses_encoded_backslashes_tabs_and_newlines` sends the encoded forms through a real entry node to a real peer, and checks the ordinary `v1/status` relay still answers beside them.

The relay also had to learn to stop waiting (#2393). It reads the peer's whole answer before replying, so it can cap it at 8 MiB, but only `send()` had a deadline, and `send()` returns as soon as the headers arrive. `v1/events` is on the allowlist and the caller's query string goes along with it, so `?follow=true` asked the peer for an event stream that never ends, and the relay sat collecting keep-alives until the caller gave up. A peer that sent its headers and then stalled did the same to any route. Now the send and the body loop run inside one `tokio::time::timeout`, so a relayed request ends within its 30 seconds whatever the peer does, and a followed `v1/events` is refused with a 400 before anything is sent: `/v1/events?follow=true` on any node already follows the whole cluster. `the_relay_gives_up_on_a_peer_that_stalls_mid_answer` stands up a peer from a bare `TcpListener` that writes the headers and one chunk and then goes quiet, and checks the relay answers 504.

### Node-only routes stay node-only

A forwarded request has a second property that matters. The node sends it over its own TLS connection, which presents its own client certificate. Most routes don't care: they authorise the bearer token the request carries, and a forwarded request carries the person's. But a few routes admit a *node*, and one of them, `GET /v1/cluster/master-key`, admits a node by its certificate alone, because a node that has just joined has no service token yet. The service token is derived from the master key it's asking for.

So a forwarded request now says what it is. `copy_forwarded_auth`, which every relay and leader forward already used to pass on the person's credential, also sets `x-reliaburger-forwarded-for-user`, and the lease forwarder, which copies the credential itself, sets it too. A middleware on the API router refuses any request that carries it when the matched route is node-only:

```rust
let node_only = request
    .extensions()
    .get::<axum::extract::MatchedPath>()
    .is_some_and(|route| crate::bun::authz::is_node_only(request.method(), route.as_str()));
```

`MatchedPath` is the route pattern axum matched, like `/v1/placements/{node_id}`, rather than the concrete path, so the check reads the same table as the rest of the authorisation code. A route is node-only when its matrix row names the `System` principal, or when it's in `CERTIFICATE_ONLY_ROUTES`, a one-row list for the master-key handout. A middleware added with `Router::layer` runs after routing, which is why `MatchedPath` is there to read.

The alternative was to make every node-only route demand the service token as well. Renewal and the other `System` routes already do. The master-key route can't, for the reason above, and a marker that the forwarding node adds is something no forwarded request can leave out. A client can set the header itself, but all that gets it is a 403.

A static test, `every_route_that_reads_the_tls_peer_is_node_only`, reads every mounted handler's source, and any handler that takes a `TlsPeerCertificate` must sit on a node-only route. A suite test, `a_request_forwarded_for_a_person_is_refused_by_node_only_routes`, presents a valid member certificate with the marker and gets a 403 from the master-key route and from renewal, then drops the marker and gets the key.

### Scope on the routes that name no app

The source check above is good at one thing: a route whose pattern names an app. The `/v1/status` story showed what it can't see, and a review of the 0.3.0 train found four more places where a namespace-scoped token reached past its namespace. None of them names an app in its path, which is exactly why they got through.

**The dashboard.** A token scoped to `shop` that logs in to the dashboard keeps its scope on the session cookie; we made sure of that back when sessions arrived. But the overview at `GET /`, the apps table at `/ui/fragment/apps` and the node page at `/ui/node/{name}` never asked the session anything. The overview passed the caller's `AuthContext` to the summary at the top and nowhere else, so the counts were right and the table under them listed every namespace's apps. The node page asked a peer for its instances with the service token and rendered whatever came back.

The fix is the closure from `/v1/status`, once more. `gather_dashboard_apps` and the node handler take the caller's `auth` and keep only what `authorize_scoped` allows:

```rust
let visible = |app: &str, namespace: &str| {
    crate::sesame::auth::authorize_scoped(auth, app, namespace).is_ok()
};
desired.retain(|app| visible(&app.app, &app.namespace));
```

The node table's per-node app counts go through the same filter, so a count can't tell you what the table won't. So does the alert panel. An alert carries the labels of the series it fired on, and every per-app series has `app = "<namespace>/<app>"`. A scoped caller sees an alert only when that label names an app in its scope. An alert on a node's own CPU names no app at all, so, like a node's events, it's for unscoped callers only. `/v1/alerts` had the same gap and takes the same filter. `namespace_scoped_token_sees_only_its_namespace_on_the_dashboard` runs the four pages against an agent and a peer that each run an app in `team-a` and one in `team-b`, and its mirror image checks that an unscoped token still sees both.

**Clearing every fault.** `DELETE /v1/fault?service=web` with no namespace clears `web`'s faults in every namespace, and it already refused a scoped token. `DELETE /v1/fault` with no `service` at all clears every workload fault in every namespace, which is wider, and it didn't. The `match` on the query had a `None => None` arm with no check in it. It now calls `require_unscoped`, as its narrower neighbour does, and the manual's line about only an unscoped admin clearing every fault is finally true. A scoped Deployer clears its own faults by naming a service and a namespace it may touch.

**Node faults and log exports.** Two writes had the same shape as the clear: an Admin-only route that names no app, whose handler checked the role and the `[permission]` block and stopped there. `POST /v1/fault` with a node fault (`node-kill`, `node-drain`, `node-pressure`, a council partition) acts on every tenant the node runs, and `POST /v1/logs/export` ships every tenant's logs to a destination the caller picks. An Admin token scoped to `team-a` got an export of another namespace's log file, and for a node fault it passed every access check and stopped at the safety check behind them, in a one-node test. Each now calls `require_unscoped`, the export through the `authorize_log_archive` helper its two neighbours already used. Have you noticed what the three stories share? `enforce_cluster_permission` sounds as if it covers "cluster-wide", and it only reads the `[permission]` block. A scope is a separate question, and a cluster-wide route has to ask both.

**Ingress hosts.** Wrapper keeps one list of routes per host and picks the longest matching path prefix, then the path, then the app name. That's what lets `shop/web` serve `/` and `shop/api` serve `/api` on the same host. It also meant nothing asked who owned a host. A Deployer scoped to `dev` could apply `dev/aaa` on `shop.example.com` at `/login`, and every node would send `shop`'s login requests to it. A longer prefix wins outright.

Checking the exact host and path wouldn't help, because a longer prefix is a different path. So the rule is about the host: on the leader's apply path, a scoped token may put an app on a host only if every app already serving it is inside the token's scope. An app that already serves the host keeps it through later applies. Without that, an admin who shared a host between two namespaces would leave both tenants unable to redeploy their own apps. Unscoped tokens skip the check, since they could change any of those apps directly. `authorize_ingress_hosts` is a plain function over the manifest and the desired state, which makes it easy to read:

```rust
let id = crate::meat::types::AppId::new(name, namespace);
if desired.apps.get(&id).is_some_and(serves) {
    continue;
}
let outside_scope = desired.apps.iter().any(|(existing, existing_spec)| {
    serves(existing_spec)
        && crate::sesame::auth::authorize_scoped(auth, &existing.name, &existing.namespace)
            .is_err()
});
```

`Option::is_some_and` takes a closure and returns `true` only when the option holds a value the closure accepts, so "the app exists *and* already serves this host" is one expression with no `match`. `serves` is itself a closure that borrows `host`. A closure that captures only shared references is `Copy`, so we can hand it to `is_some_and` and still call it on the next line. Hosts are compared lowercased, as the routing table keys them, so `SHOP.Example.com` is the same host.

The first version of this check sat on one path, and a review of it found the others at once. `relish apply` isn't the only way an app spec gets written. A manifest with a job in it goes down the job lifecycle instead of `cluster_apply`, so an app beside a job skipped the check. A proposal writes specs too: when a person approves it, and again when someone undoes it, putting each app back as it was. So the check became `authorize_ingress_apps`, which takes any list of `(AppId, &AppSpec)` pairs, and every one of those paths calls it with the caller it acts for. Creating a proposal checks the author. Approving checks the approver, against the cluster as it is by then, since the host may have been taken in the meantime. Undoing checks the undoer against the `before` specs. A policy can also approve a pending proposal later, from the leader's reaper, with nobody's request in hand. There the check runs as the author, whose scope the reaper reads from the stored token, against the cluster at that moment. `approve_with` already takes an optional action to run just before it writes, and whatever the action returns becomes the proposal's failure reason in the same Raft entry. So the host check is that action, and a host taken since the proposal was made fails it with a sentence saying why. GitOps doesn't need it: it syncs a repository that only an unscoped admin can configure, so it writes with that admin's authority.

`impl IntoIterator<Item = (AppId, &'a AppSpec)>` is how the function says "anything I can loop over that yields these pairs". The `'a` is a lifetime: it ties the borrowed specs to whatever owns them, a `Config` on the apply paths and a `Proposal` on the others, without the function caring which. Both callers build the pairs with a `map` or `filter_map` over their own data, and nothing gets copied into a `Vec` first.

**The token audience.** Every workload gets a JWT with the audience `spiffe://CLUSTER`. That's the token it hands to its peers and to a cloud provider's workload identity federation. The API accepted the same token as a read-only login confined to the workload's app. So any party a workload gave its token to could present it to the API for the rest of its hour. The access was narrow (read-only, one app), but a credential meant for others shouldn't log in to our API at all.

The JWT checks (see "Constraining the JWT", later in this chapter) already compare `aud` against an expected value; the API was simply expecting the same one as everyone else. Now the council mints two tokens at once, with the same claims and different audiences:

```rust
let token = mint(&claims)?;
let api_token = mint(&crate::sesame::types::WorkloadJwtClaims {
    aud: vec![crate::sesame::oidc::api_audience(cluster_name)],
    ..claims
})?;
```

`..claims` is the struct update syntax from chapter 1, here taking every field but `aud` from an existing value rather than from `Default`. It moves `claims`, which is fine: it's the last use. Bun writes the second token as `api-token`, beside `token`, and `WorkloadJwtVerifier` builds its constraints with `JwtConstraints::for_api`, which expects `reliaburger-api:CLUSTER`. Neither token passes for the other. We considered requiring the workload's mTLS certificate alongside the JWT instead. That would need the API listener to trust the Workload CA for client certificates, a much bigger change than a second string in `aud`.

One Rust detail in the minting: the two tokens exist only when the cluster has an OIDC key, so the code builds an `Option<(String, String)>` and splits it with `Option::unzip` into the `Option<String>` pair the result struct wants. Without OIDC both are `None`, and both files are written empty, as `token` always was.

### Four reads that answered everyone

We'd fixed `/v1/status`, the dashboard and the fault list, each time with the same closure, and each time we said the lesson was "a route that names no app needs a filter". Then a review before 0.4.3 listed the `AnyToken` routes whose handlers took no `AuthContext`, or took one and only checked the role. Four status reads were on it. A workload's own JWT is a read-only context scoped to its app (`workload_context`), so "any token" here included every container in the cluster.

The rule we settled on has two halves. Filter where a sibling filters, and leave out what can't be filtered. And do both on the node that authenticated the caller, never on a view fetched with the node's own service token: the peer that answers a service token can't know who asked.

**Moves.** `GET /v1/moves` took no caller at all. `scope_moves` keeps the records whose app `authorize_scoped` allows, and that's nearly the whole fix:

```rust
moves.retain(|record| {
    let app = &record.replica.app;
    crate::sesame::auth::authorize_scoped(auth, &app.name, &app.namespace).is_ok()
});
for record in &mut moves {
    if record.mode == crate::moves::MoveMode::Restore {
        record.restore = None;
        record.reason = None;
    }
}
```

`for record in &mut moves` borrows each element mutably in turn, so the loop edits the vector in place; in Go you'd index (`moves[i].Restore = nil`), because ranging gives you copies. The second half is the part that needed a decision per field. What does a sibling show a scoped caller about its own app? `GET /v1/status` shows the nodes its instances run on and `GET /v1/fault` shows who injected a fault, so a move's nodes, its volumes' mount paths and `requested_by` stay. A restore's source is different: the object store's URL and the archive keys describe the cluster's backup store, which holds every tenant's archives. `restore` is an `Option`, so we set it to `None` and the record's type doesn't change. Its `reason` goes too, because it's free text a node wrote and can quote the store. The record still says `mode: restore`. That's the moves list and nothing more: the restore's events were written with the store's URL in their message, and `/v1/events` shows a scoped caller its own apps' events, so the URL is still there to read. Stored free text doesn't take a filter, and rewording the event is its own change.

**Diagnostics.** `GET /v1/diagnostics` is mostly about the node: its disks, its certificate, its backup loop. Two lists in it are about tenants, each instance's CPU throttling and latency histogram, and they went to every caller. `relish wtf` reaches this route on other nodes through the node relay, so we checked which credential the relay forwards. It's the caller's own (`copy_forwarded_auth`), which means the node that answers knows who asked, and the filter can live in the handler:

```rust
fn scope_instance_evidence<T>(
    mut source: DiagnosticSource<Vec<T>>,
    visible: impl Fn(&T) -> bool,
) -> DiagnosticSource<Vec<T>> {
    if let DiagnosticSource::Available { value, .. } | DiagnosticSource::Degraded { value, .. } =
        &mut source
    {
        value.retain(visible);
    }
    source
}
```

It's generic over `T` because the two lists hold different structs, and the caller passes a closure that knows where each keeps its app and namespace. `impl Fn(&T) -> bool` in argument position means "any type that can be called like this", decided at compile time; it's how Rust spells a callback without a function pointer. The `|` in the `if let` is an or-pattern: both variants carry a `value`, and one arm binds it for either. A source that couldn't be read keeps saying so to everyone.

**GitOps.** `GET /v1/gitops` did check the role, and the matrix comment beside it said why that was enough: "anyone may read the status (it never carries credentials)". True, and beside the point. The answer carried the repository's URL, the name of every permission and policy GitOps owns, and the sync's history with its commit messages and per-file errors.

The structured part filters like everything else: `owned.apps` through `authorize_scoped`, `owned.namespaces` down to the ones the token's scope names. The free text doesn't. One repository holds every tenant's files, so a commit message or an error such as `team-b/billing.toml: unknown field` can name anyone, and we're not going to parse prose to find out. Could we have kept the messages that mention only the caller's apps? Only by guessing, and a filter that guesses is a leak with extra steps. So a scoped caller gets the sync's numbers (phase, times, failures in a row, change counts) and none of its words. "Anyone may read the status" is still true, for a narrower meaning of status.

The same sync state had two more ways out, and a fix that closed one of three would have been a comment, not a fix. The dashboard's `/ui/gitops` page rendered it for any session, and a scoped token's session is still scoped. The cluster summary behind `relish status` carried the last commit and the last error. Both now go through the same door: the page handler calls `scope_sync_state` and renders a shorter page, and the summary's GitOps section joins capacity, logs and alerts as `Section::not_visible`, which a scoped `relish status` already knows how to print. The page test logs in with a scoped token, takes the cookie and reads the page with it, because a session is the caller that page actually gets.

**ACME.** `GET /v1/acme` listed every host in the cluster with a certificate, and the account's contact email with them. Whose is a host? The state machine keys certificates by host name, with no owner, so the handler works it out from the routes: the hosts of the `tls = "acme"` routes of the apps in the caller's scope.

```rust
let own = crate::wrapper::routing::acme_hosts(
    desired
        .apps
        .iter()
        .filter(|(app, _)| {
            crate::sesame::auth::authorize_scoped(Some(caller), &app.name, &app.namespace).is_ok()
        })
        .filter_map(|(_, spec)| spec.ingress.as_ref()),
);
status.for_hosts(&own)
```

`filter_map` filters and maps in one pass: the closure returns an `Option`, and only the `Some` values come out, here each app's `[ingress]` if it has one. A host with a certificate and no route any more belongs to nobody, so only an unscoped caller sees it. The account goes whole (settings, URL, its own failure), and so does the CA's rate-limit pause, whose reason is the CA's own sentence about whichever host tripped it.

That last one costs something. A scoped `relish wtf` can no longer say "the cluster has no ACME account", because it can't see the account. Worse, its `acme` check would have gone on to print an OK row, "every host has a current certificate, or its first order is running", over an account that can't be created. A check that can't see half its evidence mustn't vouch for the whole. `wtf` already had a row for that, UNKNOWN, which it uses when a node doesn't answer. So the collector marks an answer with hosts and no settings as `Evidence::Degraded` with the reason "the ACME account needs an unscoped token": the hosts' own failures are still found, and the OK row gives way to the UNKNOWN one. GitOps gets the same treatment. How does `relish` know the answer was trimmed, with no field saying so? From the answer's shape: hosts without settings, or a node that says it compared its `[gitops]` with a cluster configuration it didn't send. That leaves two corners where a scoped token still reads the old text, and the manual lists them. A flag in the answer would close them, and it would be a format change, so it waits.

Every one of these has a test with the same three callers, in `src/bun/api/scope_tests.rs`: an unscoped reader, whose answer must not change; a reader scoped to `team-a`; and a context shaped like a workload's JWT, scoped to `web` in `team-a`. Each test seeds entries inside and outside those scopes, and the scoped answers are searched as text for the names that mustn't be there. Searching the JSON for `billing` is crude. It also catches the field we forgot to think about.

### Don't hash under a lock

The last gap is a performance-and-availability one, and it's a nice illustration of how a lock in the wrong place turns a slow function into a denial of service.

Argon2id is slow *on purpose*. That's what makes it a good password hash: an attacker who steals the hashes can't brute-force them cheaply. But we were verifying bearer tokens by running Argon2 **while holding the token-store read lock**, and against **every stored token in turn**. Two problems fall out of that. First, every authenticated request serialised behind every other one's hashing, and the Raft-driven token refresh (a writer) queued behind them all. Second, a flood of junk bearers meant a flood of concurrent Argon2 hashes, each one deliberately expensive, happily pinning every core.

Three changes fix it. Clone the token list out from under the read lock and release the lock *before* hashing, so verification never blocks a writer:

```rust
let tokens = {
    let guard = state.tokens.read().await;
    guard.clone()
};
```

Reject bearers that don't even *look* like ours before spending a single hash on them. Every token we mint is `rbrg_` followed by 64 hex characters, and that shape is not a secret, so a string check is a safe short-circuit:

```rust
pub fn looks_like_token(candidate: &str) -> bool {
    let Some(hex) = candidate.strip_prefix("rbrg_") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}
```

And bound the real hashing with a semaphore, on a blocking thread so it never parks an async worker:

```rust
static VERIFY_PERMITS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_VERIFICATIONS));

let permit = VERIFY_PERMITS.acquire().await?;
let ctx = tokio::task::spawn_blocking(move || {
    let _permit = permit;
    authenticate(&candidate, &tokens)
})
.await?;
```

A `Semaphore` is a counter of permits: `acquire()` waits until one is free, and the permit is released when it drops. We hand it to the blocking closure so it's held for exactly the hashing and no longer. `spawn_blocking` moves CPU-heavy work off the async runtime's worker threads onto a dedicated pool; running Argon2 directly on an async task would stall every other task sharing that thread. Now a burst of bad bearers is turned away by a string check, the few that get through hash off-lock and at most four at a time, and an honest caller's request isn't stuck behind anyone's brute-force attempt.

### Don't let the hash keep its memory

The permits bound how much Argon2 runs at once. They said nothing about what it leaves behind, and a release soak found that out for us.

In the 0.2.0 candidate 4 soak, node 1's Bun sat between 870 MB and 1.13 GB on a 2 GiB VM, and `memory_high` fired. Node 1 serves the API, so every `curl` from the job controller and every `relish` call from the harness lands there, and each one carries a bearer token. Its peers, which serve no API, sat near 200 MB. The soak records Bun's RSS every 13 seconds or so, and the numbers had a strange shape: from one sample to the next, RSS moved by 19,400 KB, or 38,900, or 58,300, or 97,100. Nearly every change was a whole multiple of 19,456 KiB. That's 19 MiB, the `m_cost` of `Argon2::default()`: one Argon2id hash fills nineteen thousand 1 KiB blocks.

So the memory was Argon2's working space, and it wasn't going back. The `argon2` crate allocates those blocks with `vec!`, so they come from the process's allocator, which is glibc's `malloc`. Two things in glibc keep them:

- **Arenas.** glibc gives threads separate heaps (arenas, up to eight per CPU, so sixteen on a two-CPU VM) so they don't fight over one lock. A thread that allocates gets an arena and keeps it. Our hashes run on Tokio's blocking pool, whose threads start when there's work and exit after ten idle seconds, so over an hour the hashes visit every arena. A freed block goes back to its own arena, not to the kernel, and the next small allocation that lands in the middle of it pins it there.
- **The sliding mmap threshold.** glibc serves a large allocation (128 KiB and up, at first) with its own `mmap` and unmaps it on `free`. But when it frees one of those, it raises the threshold to that size, on the theory that the program will ask again. After the first hash, every later 19 MiB request comes from an arena, and glibc only gives the top of an arena back to the kernel once more than twice the threshold (38 MiB) is free there.

None of this is a leak. Every byte is freed, and a heap profiler would show nothing live. The allocator just keeps it.

The fix takes Argon2's memory away from the allocator altogether. The crate has a second entry point, `hash_password_into_with_memory`, that hashes into blocks you hand it. We hand it a private anonymous mapping of our own, and unmap it the moment the hash is done:

```rust
struct WorkingMemory {
    map: memmap2::MmapMut,
    blocks: usize,
}

impl WorkingMemory {
    fn new(blocks: usize) -> std::io::Result<Self> {
        let bytes = blocks.checked_mul(Block::SIZE).ok_or_else(/* … */)?;
        let map = memmap2::MmapOptions::new().len(bytes).map_anon()?;
        Ok(Self { map, blocks })
    }

    fn blocks(&mut self) -> &mut [Block] {
        // SAFETY: page-aligned, exactly `blocks * Block::SIZE` bytes, and
        // zero bytes are a valid `Block` (128 `u64`s).
        unsafe { std::slice::from_raw_parts_mut(self.map.as_mut_ptr().cast::<Block>(), self.blocks) }
    }
}
```

`map_anon` asks the kernel for fresh, zero-filled pages that belong to no file. When a `WorkingMemory` drops, `MmapMut`'s own `Drop` calls `munmap`, and the pages go straight back to the kernel: no arena, no threshold, nothing for glibc to hold on to.

The `unsafe` block turns raw bytes into a Rust type, so it deserves a closer look. `std::slice::from_raw_parts_mut` builds a `&mut [Block]` from a pointer and a length, and the compiler can't check either. We have to promise four things ourselves. The pointer is aligned for `Block`: a page is aligned to at least 4 KiB, and a `Block` needs 64 bytes. The memory really holds that many `Block`s: we mapped `blocks * Block::SIZE` bytes, and two `const` assertions check `Block`'s size and alignment at compile time. Every bit pattern in it is a valid `Block`: a block is just 128 `u64`s, and the zero page is exactly `Block::new()`. And nothing else touches that memory while the slice exists. That last one the borrow checker does for us: `blocks` takes `&mut self`, so the slice borrows the mapping and can't outlive it or alias it.

Verifying a bearer and minting a token both go through one helper, `hash_off_heap`. Verification reads the variant, version, cost and salt from the stored hash, as the crate's own `verify_password` does, and compares the result with `password_hash::Output`'s `==`, which runs in constant time. A hash the crate made still verifies, a hash we mint still verifies with the crate, and a hash with other parameters verifies with its own. Unit tests pin all three, because a hand-rolled verifier that quietly accepted the wrong thing would be far worse than a fat heap.

`tests/auth_memory.rs` was the test we wrote first. Like the upgrade and connection memory tests, it was a binary with a counting global allocator, so it sees every heap byte the check asks for. Checking a bearer against three stored tokens peaked at 19,922,944 heap bytes before the fix: one Argon2 block array, 19,456 KiB to the byte. After it, the same check stays under a 1 MiB ceiling, and so do refusing a wrong secret and minting a token.

A heap test proves the bytes left the heap. It can't prove RSS, so we reproduced the soak in a two-CPU, 2 GiB Lima VM with swap off: one Bun, six job runs of the soak's calibration mix (262,144-task arrays and 512-task long runs on the process runtime), and the soak's request mix, each request a fresh `curl` through a forwarder that holds the connection open until Bun's idle timeout, as Lima's does. Thirty minutes, with a Bun restart at ten:

| Load | Bun | Before: median RSS | Before: peak | After: median RSS | After: peak |
|---|---|---|---|---|---|
| The soak's mix | first | 506 MiB | 639 MiB | 154 MiB | 230 MiB |
| The soak's mix | after the restart | 437 MiB | 578 MiB | 171 MiB | 247 MiB |
| Three times the mix (20 minutes, restart at five) | first | 564 MiB | 621 MiB | 219 MiB | 265 MiB |
| Three times the mix | after the restart | 507 MiB | 582 MiB | 221 MiB | 297 MiB |

Before the fix, 133 of the 158 RSS changes bigger than 5 MB in the first run were whole multiples of 19,456 KiB, the soak's signature reproduced. After it, the peaks are the four permits' mappings coming and going while hashes run, and RSS falls back as soon as they finish. The `memory_high` line, 70% of 2 GiB, is 1,434 MiB; the worst we saw after the fix is about a fifth of that. Our forwarder held 100 to 200 connections against the soak's 200 to 430, so the soak's own numbers will be higher, which is why the next soak, not this table, gets the last word.

Argon2 itself didn't change. A hash still needs 19 MiB while it runs, and the four permits still bound that at 76 MiB at once. The difference is that the 19 MiB goes back when the hash is done.

All of this held until 0.2.1, when we asked why the hash was slow at all. Chapter 4's "Token validation" tells that story: our tokens are 256 random bits, not passwords, so Argon2id bought no security and cost every request tens of milliseconds and about 19 MiB. With SHA-256 in its place a verification takes microseconds, which is less than the semaphore and the thread hop cost on their own, so both went (#912), and `WorkingMemory` and `tests/auth_memory.rs` with them: SHA-256 has no working memory to give back. `authenticate` checks the shape, hashes once and compares digests inline on the request's own task. Two of the three changes stayed: the middleware still clones the token list out from under the read lock (the handler it calls next can be slow, even if the hash isn't), and the shape check still turns junk away before any hashing.

### Escaping for the context you're in

One more, smaller and easy to get wrong. The dashboard embeds chart configuration as JSON inside a single-quoted HTML attribute: `data-chart-config='{...}'`. Our `escape_html` escaped `&`, `<`, `>`, and `"` — but not `'`. So a chart title or label derived from an app name containing an apostrophe could close the attribute early and inject markup. A value like `x' onload='alert(1)` is all it takes.

Escaping is context-sensitive. What's safe between tags isn't necessarily safe inside a single-quoted attribute. The fix is one line, escape the apostrophe too, so the output is safe in either quote style:

```rust
.replace('\'', "&#39;")
```

The lesson generalises past this one attribute: match your escaping to the exact syntactic slot the value lands in, and when in doubt, escape both quote characters so a value can't jump contexts.

## Who did what

After an incident, the first question is usually "who changed this?" Reliaburger had an answer of sorts: token creation, CA rotation, secret rotation and fault injection each recorded an audit event, attributed to the credential that asked. But those events went into the same 1024-entry ring as every health check, deploy and job completion. A busy task array finishes runs by the hundred, so an admin's `token.created` could be pushed out of memory within seconds of happening, and a Bun restart emptied the ring outright. Worse, the actions you'd most want to trace (apply, delete, exec, upgrade, decommission) recorded nothing at all. The security runbook's step "audit all cluster activity during the compromise window" had nothing to read.

The fix was to give the audit trail a store of its own (plan group G16 in the [0.2.0 audit](https://github.com/reliaburger/reliaburger/issues/674)). The ring stays as it was, for the TUI and the live stream. Every node also keeps `bun::audit::AuditLog`: JSON Lines under `[storage] data/audit/`, one record per action, synced to disk before the API answers.

### A thread that owns the files

Writing a file blocks. A Tokio worker thread that blocks stalls every task scheduled on it, so the log's file I/O lives on one dedicated thread, fed through a channel:

```rust
std::thread::Builder::new()
    .name("audit-writer".to_string())
    .spawn(move || run_writer(writer, receiver, thread_failures))
    .map_err(AuditError::Thread)?;
```

`run_writer` loops on `receiver.blocking_recv()`, the synchronous twin of `recv().await` that a non-async thread can call on a Tokio channel. When every `AuditLog` handle has been dropped, the channel closes, `blocking_recv` returns `None` and the thread ends. No shutdown flag needed. We chose a thread over `spawn_blocking` because this one runs for the life of the process, and the blocking pool is for jobs that finish.

Each record travels with a `oneshot` sender, and `AuditLog::submit` hands the caller the other end, wrapped as an `AuditReceipt`:

```rust
pub async fn written(self) -> bool {
    let Some(receiver) = self.0 else {
        return false;
    };
    matches!(
        tokio::time::timeout(AUDIT_WRITE_TIMEOUT, receiver).await,
        Ok(Ok(true))
    )
}
```

The writer appends the line, calls `sync_data`, and only then sends `true`. An API handler awaits the receipt before replying, so an action you saw acknowledged is on disk. The agent loop, recording `fault.expired`, just drops the receipt. One method, two policies, and the caller chooses. `written` takes `self` by value, which means a receipt can only be waited on once; the compiler won't let you read the answer twice and wonder which one was real.

A failed write (a full disk, a directory that vanished) increments a counter, prints a line and returns `false`. It never fails the request. That was a deliberate call: an operator whose disk is full must still be able to delete the app that's filling it. `GET /v1/audit` turns the counter into a warning, so the gap isn't silent.

### Bounded, in segments

An append-only log that never shrinks is a disk-full incident with a delay. The log is split into eight segments that share `[storage] audit_max_bytes` (64 MiB by default). A record that would push the newest segment past its share starts a new one, named after its first sequence number and zero-padded (`audit-00000000000000000417.jsonl`), so sorting the file names sorts the segments by age. When the total passes the bound, the oldest segment goes. Dropping a whole file is cheaper and safer than rewriting one, and it means what survives is always an unbroken run of the newest records, which `oldest_segment_is_dropped_first` checks.

A crash mid-write can leave half a line at the end of the newest segment. On open, the writer ends it with a newline, and the reader skips any line that doesn't parse. The sequence number carries on from the last whole record, so a restart never reuses one.

### One layer instead of thirty handlers

The obvious way to audit apply, delete, exec, rollback and the rest is a `record_audit(...)` call in each handler. That's about thirty call sites, each with several early returns, and the first handler someone adds next year won't have one. So most auditing happens in one axum layer, `audit_layer`, that wraps every authenticated route. It sits inside the auth layer, so the caller's `AuthContext` is already in the request's extensions, and it knows the matched route pattern (`MatchedPath`), the path parameters and, after the handler has run, the status. If the route is in `AUDITED_ROUTES` and the response is a success, it writes the record. Refusals get their own record, which we'll come to below.

Some handlers know things the path doesn't. An apply's namespace is in the manifest, a decommission's target node is in the JSON body. Passing those back up through every return path would undo the point of the layer, so the handler *annotates* the request instead:

```rust
crate::bun::audit::annotate(audit::manifest_audit_note(&config));
```

`annotate` writes into a task-local, a value that belongs to the current Tokio task the way a thread-local belongs to a thread:

```rust
tokio::task_local! {
    static REQUEST: RequestAudit;
}
```

`task_local!` is a macro that declares the slot; `REQUEST.scope(value, future)` runs `future` with the slot filled, and `REQUEST.try_with(|request| ...)` reads it from anywhere inside, returning an error (rather than panicking) when called outside a scope. The layer opens the scope around the handler, so the handler and everything it awaits see the same `RequestAudit`. That struct holds the caller's address and a `RefCell<AuditNote>`. We met `RefCell` in chapter 7: it lets you mutate through a shared reference, checking the borrow at run time. `try_with` only ever gives you `&RequestAudit`, so the note has to be a `RefCell` for `annotate` to change it. The same task-local is how a fault or token handler, deep inside its own helpers, learns the address the request came from without a new parameter on every function between the router and the record.

Is a task-local hidden state? A little. It's scoped to one request, though, and the alternative was threading a source address through dozens of signatures. We kept it to two facts (the address and the note) and made `annotate` a no-op outside a request, so background code that calls it by accident does nothing rather than crashing.

### Making every route choose

A layer driven by a table has the same weakness as the handlers it replaced: someone has to add the new route to the table. So `every_mutating_route_is_audited_or_exempt` walks the route matrix from earlier in this chapter and fails for any `POST` or `DELETE` route that isn't in exactly one of three lists: audited by the layer, audits itself (tokens, CAs, secrets and faults, which record richer details), or exempt with a written reason (node-to-node plumbing, heartbeats, reads that happen to be `POST`). Adding a route now means making a decision, in a place a reviewer will see it.

### Reading it back

`GET /v1/audit` takes `since`, `until`, `action` (exact, or a family like `fault.*`), `principal`, `app` and `namespace`, and returns the newest matching records, oldest first. With `?cluster=true` the node asks every live member for its records and merges them by `(timestamp, node, sequence)`, naming any member that didn't answer. It forwards the *caller's* token rather than the cluster service token, so each node repeats the authorisation itself, and the service token never needs to be able to read the log. That matters: the log lists every principal and the addresses they work from, which is exactly the map an attacker holding a stolen node credential would want. Reading needs an unscoped Admin with `admin` across the cluster. `relish audit` wraps it, with `--since 2h` style times.

### The apply with no name

Apply two apps in one manifest and what does the table say? For a long time, this:

```text
ACTION       TARGET
app.applied  @default
```

The manual promised that each record names the app it touched, and for a one-app apply it did. With two, `manifest_audit_note` had no single name to put in `app`, so it left it empty and wrote `backend@default,frontend@default` under `details.workloads`. The table only knew about `app` and `namespace`. So the names were on disk and in `-o json`, and nowhere a person would look. Worse, the filters had the same blind spot. An apply across two namespaces has no `namespace` either, so `--namespace payments` skipped it, and `relish events --app backend` skipped every multi-app apply there was. `relish audit` had no `--app` at all.

We could have written one record per app, and for a moment that looks tidier: `app` is always set, and every filter just works. But a record is one request. One person ran one command from one address, and it succeeded or failed as one. Ten records for that lie about how many things happened, make `--limit` count apps rather than actions, and let a 500-app manifest write 500 synced lines before answering. So a record stays one request, its JSON stays as it was, and the readers learn to read the list. `WorkloadList` parses it in one place:

```rust
pub fn from_details(details: &'a BTreeMap<String, String>) -> Option<Self> {
    let mut listed: Vec<&str> = details.get("workloads")?.split(',').collect();
    let unlisted = listed
        .last()
        .and_then(|last| last.strip_prefix('+')?.strip_suffix(" more")?.parse().ok());
```

The `'a` is a lifetime. It says the `&str`s in the list borrow from `details`, so the compiler won't let a `WorkloadList` outlive the map it points into, and we parse a list without copying a single name. In C you'd keep that rule in your head. Go's garbage collector would quietly keep the string alive for you, and Python's would too. Here it's written in the signature. The `?` inside the closure works too: the closure returns an `Option`, so a last entry that isn't shaped like `+5 more` just gives `None`.

That `+5 more` is the awkward bit. `summarise_names` keeps twenty names so that one huge manifest can't make a huge record, which means `--app` can't know what the other five were. It has two choices: say no and maybe hide the apply you're hunting, or say yes and maybe show one line too many. After an incident, a false negative is the expensive one, so `may_name` says yes. The table has less room than the record, so it shows eight names and counts the rest.

### Recording the refusals

Our first version recorded only successes, on the theory that a refused request changed nothing. That's true, and beside the point. After an incident you want to know who tried the door, not just who got in: a token probing namespaces it doesn't own, a stolen credential bouncing off a `[permission]` block, a script hammering `fault inject` with no token at all. So every audited route now records its refusals as `api.refused`, with the principal (or `anonymous`), the source address, the route, the namespace when we know it, and a reason: `unauthenticated`, `forbidden` or `scope`.

Where should that happen? Not in `audit_layer`. A request with a bad token is answered by the auth middleware with a 401 and never reaches a layer inside it. So there's a second layer, `refusal_layer`, *outside* the auth layer, which sees every response on its way out. It knows the route and the status, but not who the caller was: the `AuthContext` lived in the request, which was consumed on the way in. The inner layer does know, so on a 401 or 403 it hands that knowledge outwards on the response:

```rust
response.extensions_mut().insert(RefusedCaller {
    principal,
    token_name,
    app: note.app,
    namespace: note.namespace,
});
```

An axum (really, `http` crate) request or response carries *extensions*: a map keyed by type, so `insert` stores one value of each type and `extensions().get::<RefusedCaller>()` gets it back. The `::<RefusedCaller>` part is Rust's "turbofish", which names a generic function's type parameter when the compiler can't infer it. Extensions never go on the wire, so a private struct can ride along to the outer layer, which takes it back off with `remove`. `RefusedCaller` isn't `pub`, so nothing outside the module can read or forge one.

The `reason` uses the same trick. A 403 might be a role check, a permission block or a scope check, and we didn't want to tell them apart by parsing error messages. So the scope checks build their refusal through one helper that marks it:

```rust
pub fn scope_refusal(message: impl Into<String>) -> Response {
    let mut response = (StatusCode::FORBIDDEN, message.into()).into_response();
    response.extensions_mut().insert(RefusalReason::Scope);
    response
}
```

`impl Into<String>` in argument position means "any type that converts into a `String`", so callers pass a `&str` literal or a `format!` result without writing `.to_string()`. A 403 without the mark is `forbidden`.

### A flood mustn't flush the log

Here's the catch. A real action costs the caller something: it needs a valid token, and it does work. A refusal costs nothing. A script with a wrong token can make thousands a second, and our log is bounded. Record every one and, within the hour, the oldest segments (the real history) are gone. The audit trail would become a denial-of-service lever against itself.

So refusals go through `RefusalLimiter`, a fixed-window counter per source address and principal. The first five refusals a minute from a source are recorded; the rest are counted; when the minute is over, one `api.refusals_suppressed` record says "45 more refused requests by anonymous from 203.0.113.9 suppressed". The source is the IP without the port, since every new connection gets a new port, and a key that includes it would never repeat.

The key is an enum whose variants carry different data:

```rust
pub enum RefusalSource {
    Caller {
        address: Option<IpAddr>,
        principal: String,
    },
    Overflow,
}
```

C has tagged unions you have to keep honest yourself; Rust's enums *are* tagged unions, checked by the compiler, and `#[derive(Hash, PartialEq, Eq)]` makes one a `HashMap` key. `Overflow` is there because the limiter's memory must be bounded too. An attacker with a botnet, or an IPv6 /64, has an endless supply of addresses, and a map with one entry per address is a memory leak with extra steps. The limiter tracks at most 256 sources; while the table is full, refusals from new sources are counted together under `Overflow`. On top of that, all sources together get at most 100 records a minute, so even 256 busy sources can't write more than a few hundred KiB an hour.

Closing windows is a sweep over the map:

```rust
self.sources.retain(|source, window| {
    if !window.closed_at(now) {
        return true;
    }
    if window.suppressed > 0 {
        summaries.push(SuppressedRefusals { /* ... */ });
    }
    false
});
```

`retain` keeps the entries for which the closure returns `true` and drops the rest, in one pass. The closure borrows `summaries` mutably while `retain` borrows the map, which is fine because they're different values; the borrow checker only objects when two mutable borrows could touch the same thing. The sweep runs on every refusal, so the next refusal from anyone carries the summaries that are due, and a small task runs it every 15 seconds too, so a burst that simply stops still gets its summary.

Notice what the limiter *doesn't* do: it doesn't read the clock. `admit(source, now)` takes the time as an argument. That made the tests trivial: `a_burst_of_refusals_is_summarised_not_stored_one_by_one` sends fifty refusals at one instant and the fifty-first a minute later, with no sleeping and no paused runtime. It also means a clock that steps backwards keeps a window open (`saturating_sub` stops at zero) instead of underflowing.

Last, the log now counts toward the node's disk pressure, alongside task data (chapter 17). It stays within `audit_max_bytes` regardless, but the disk doesn't know which directory a byte belongs to.

### One call, one record

A follower can't write to the council, so it forwards writes to the leader: `relish cordon node-3` sent to node-2 becomes node-2 posting the same request, with your token, to node-1. Both nodes run `audit_layer`, both see a success, and from the day the audit log shipped both wrote a record. `relish audit --cluster` showed every forwarded action twice, once with your address and once with the follower's (#3143).

The obvious fix is one line on the leader: skip the record when the request carries the forwarding header. Can you see the problem? Anyone can set a header. A script that adds `x-reliaburger-forwarded: 1` to its own calls would vanish from the trail, which is the one place it mustn't vanish from.

So the question becomes: how does the leader know a node, not a client, sent the request? It already has the answer. Nodes talk to each other over mutual TLS, and the follower's forward goes out on a connection where it presented its own node certificate. The handshake checks that certificate against the cluster's Node CAs, and `refuse_stale_tls_peer` turns away a retired node. A client has no such certificate. So the leader trusts the forwarding header only when the connection proves a node sent it:

```rust
fn proven_forwarder(request: &axum::extract::Request) -> Option<String> {
    if !request.headers().contains_key(LEADER_FORWARDED_HEADER) {
        return None;
    }
    let peer = request
        .extensions()
        .get::<crate::sesame::renewal::TlsPeerCertificate>()?;
    crate::sesame::mtls::node_id_from_leaf(&peer.0)
}
```

The `?` after `get` works on an `Option` the way it works on a `Result`: no certificate, and the function returns `None` on the spot. Then the leader writes the one record. It's still made out to you, because the forward carries your token, and `token_name` is your token's. It names the follower as `forwarded_from` and itself as `forwarded_to`, and takes your address from `x-reliaburger-forwarded-client`, which the follower set from the same task-local we met above. A node can claim any address there, and anyone holding a node identity (an admin who enrolled a machine with a join token, say) can set it and `forwarded_from` to whatever they like. That's acceptable: a node can already do far worse, and the principal and token name still come from the token the leader checks itself, so a lying node can change where a call seems to come from, never who made it.

That fixes the leader. The follower still has to stay quiet, and it mustn't go quiet on a client's say-so either. So the leader tells it, on its answer: once the record is synced, the response carries `x-reliaburger-audited-by: node-1`. The relay that copies the leader's answer back to you turns that header into a response extension, the same private, typed side channel `RefusedCaller` uses:

```rust
pub(crate) fn carry_leader_audit(upstream: &reqwest::header::HeaderMap, relayed: &mut Response) {
    if let Some(leader) = upstream
        .get(LEADER_AUDITED_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        relayed
            .extensions_mut()
            .insert(AuditedByLeader(leader.to_string()));
    }
}
```

`audit_layer` on the follower skips its record when the extension is there, and only when it reached the leader over mTLS: in plaintext the leader never learns who forwarded a call, so a confirmation there can't be the leader's own. A header you put on your request never becomes that extension: only the leader's answer is read. On the leader, the layer takes any `x-reliaburger-audited-by` off a handler's answer before it decides whether to add its own, so a future relay that passes an upstream's headers along can't confirm a record the leader never wrote. A security review asked for both: neither was exploitable, but each was a single line away from being. And the default is to record. If the leader's log write failed, or it has no log, or it's an old node, there's no confirmation, and the follower writes its own record as before. Two records are untidy; none would be a hole.

The test, `a_forwarded_call_is_recorded_once_by_the_leader_naming_both_nodes`, runs it for real: the leader's router served over TLS with a node-1 certificate, the follower's client presenting node-2's, both signed by the cluster's own Node CA. A cordon through the follower leaves no record there and one on the leader, with `forwarded_from = node-2` and the test client's address. The same test then sends the forwarding headers straight to the leader with no client certificate, and checks it's recorded as an ordinary call, with no confirmation sent back. Three more pin down the defaults: a leader with no audit log, or one whose write fails, leaves the record to the follower; a follower talking plaintext records even when something answers with a confirmation; and an apply, whose answer the follower streams back through a real two-voter council, is still recorded once.

One case keeps both records: a plaintext development cluster. There's no certificate to prove anything, so the leader treats a forward like any other call. That's the honest answer for a cluster that doesn't authenticate its nodes.

What we didn't build: a central copy. Each node's log is its own, so a node you decommission takes its history with it. Shipping records to the leader, or to object storage, and chaining their hashes so tampering shows, are the obvious next steps. Neither was needed to make "who did what" answerable after a restart, which was the bug.

## Join token validation

When a new node runs `relish join --token <token> <addr>`, the join handler on the receiving agent now validates the token against SecurityState. The flow:

1. Agent reads SecurityState from the council
2. Calls `sesame::join::validate_and_issue()` — checks the token hash, verifies it's not expired or consumed, issues a node certificate signed by the Node CA
3. Writes `ConsumeJoinToken` to Raft to mark the token as used (preventing replay)
4. Returns the new node's certificate and CA chain

This closes the loop from Phase 4's PKI infrastructure — join tokens now actually work end-to-end.

## Secret key rotation

Secret encryption uses age keypairs stored in SecurityState. Each keypair has a `scope` (cluster-wide or namespace), a `generation` counter, and a `read_only` flag.

Rotation happens in two steps:

**Step 1: `relish secret rotate`** generates a new age keypair (generation N+1) and marks the current keypair (generation N) as `read_only = true`. Both keys now exist in SecurityState. The cluster encrypts new secrets with generation N+1 but can still decrypt old secrets encrypted with generation N.

**Step 2: `relish secret rotate --finalize`** removes all `read_only` keypairs. After this, only generation N+1 exists. Old secrets encrypted with generation N become undecryptable, so the operator must re-encrypt them first.

The Raft commands:

```rust
RotateSecretKey { scope, new_keypair, resealed }  // mark old as read-only, add new
FinalizeSecretRotation { scope }                   // delete read-only keypairs
```

(`resealed` is empty for every rotation but one, a namespace's first key; we'll get to it in "One key per namespace" below.)

This dual-key window means rotation is never a cliff. You start it, re-encrypt your secrets at your own pace, then finalise when ready.

### Three invariants that keep the window safe

The dual-key idea is simple, but it only holds if three things are true at once. Getting any one of them wrong turns rotation from "never a cliff" into a data-loss bug.

**Encryption picks the *active* key, not the first one.** After step 1 the vector holds two cluster-wide keypairs: generation N (read-only) and generation N+1. A naïve "find the keypair for this scope" returns whichever comes first, which after a `push` is still the old, retiring key. New secrets would then be sealed under a key you are about to delete. So `active_age_keypair` filters out the read-only keys and takes the highest generation, falling back to the newest of any generation only if every key is read-only:

```rust
pub fn active_age_keypair(&self, scope: &AgeKeyScope) -> Option<&AgeKeypair> {
    self.age_keypairs
        .iter()
        .filter(|kp| &kp.scope == scope && !kp.read_only)
        .max_by_key(|kp| kp.generation)
        .or_else(|| {
            self.age_keypairs
                .iter()
                .filter(|kp| &kp.scope == scope)
                .max_by_key(|kp| kp.generation)
        })
}
```

`filter` keeps only the matching keys, `max_by_key` picks the newest generation, and `or_else` runs the fallback closure only when the first search found nothing. The `&kp.scope == scope` compares two references; Rust dereferences both sides for you when the type derives `PartialEq`.

**Decryption tries every live generation.** A workload sealed under generation N must still open during the window, even though the cluster now encrypts under N+1. The agent asks for *all* keypairs of the scope, newest first, and tries each until one decrypts:

```rust
identities
    .iter()
    .find_map(|id| decrypt_secret(encrypted, id).ok())
```

`find_map` returns the first `Some` and stops. `decrypt_secret(...).ok()` turns a `Result` into an `Option`, so a wrong-key failure just moves on to the next identity instead of aborting. Newest-first ordering means the common case (a freshly re-encrypted secret) matches on the first try.

**Finalise refuses to empty a scope.** `FinalizeSecretRotation` deletes the read-only keys, but only after checking that an active replacement survives:

```rust
let has_active = self.state.security_state.age_keypairs
    .iter()
    .any(|kp| kp.scope == *scope && !kp.read_only);
if has_active {
    self.state.security_state.age_keypairs
        .retain(|kp| kp.scope != *scope || !kp.read_only);
}
```

Without the guard, a stray finalise on a scope that only holds read-only keys would `retain` nothing and leave the scope with no usable key, making every secret sealed under it permanently undecryptable. The guard now answers with a `Refused` response rather than a silent no-op, so the operator learns *why* nothing happened.

The API mirrors the same fail-safe instinct: a malformed body to `/v1/secret/rotate` returns `400`, never a silent default rotation. Mutating cluster key state should take a deliberate request, not a typo.

Only the council leader can write the new key, and the handler used to call `council.write` wherever the request landed. A soak in December 2026 (#2701) sent a rotation to node 1 just after a fault had moved the leader to node 2, and every rotate and finalise came back as a `500` "not the leader". The other cluster writes had long forwarded to the leader, so the fix is the same few lines they use: once the body parses, `council_to_forward_to` returns the council when this node doesn't lead, and `forward_to_leader` sends the request on with the caller's own token. The leader repeats every check, including the namespace's "has it opted in?" test, which a follower's replica could answer from stale state.

### Verify before you retire

The three invariants keep the *window* safe. But the window still ended on trust: finalise deleted the old key as soon as an active replacement existed, taking the operator's word that every stored secret had been re-encrypted. Finalise early — before re-applying an app whose config still carries generation-N ciphertext — and that secret is bricked the moment the key is gone. A guard that trusts the operator isn't a guard.

The awkward bit: you can't look at an `ENC[AGE:...]` value and tell which key sealed it. Age ciphertext deliberately doesn't disclose its recipient. So the state machine records it as metadata at the only moment it's knowable — write time. Applying an app spec encrypts new values against the scope's *active* key, so the `AppSpec` entry records the active generation for each encrypted env value:

```rust
pub struct SecretSeal {
    pub scope: AgeKeyScope,
    pub generation: u64,
}
// SecurityState:
pub secret_seals: BTreeMap<String, SecretSeal>,  // "namespace/app/ENV_KEY"
```

A `BTreeMap` rather than a `HashMap`, because it serialises in key order — snapshots stay byte-deterministic across nodes. Finalise now walks every stored app, and any encrypted value whose recorded generation is older than the newest — or that has no record at all — blocks the retirement and gets named in the error:

```
409 cannot finalise secret rotation: secrets still sealed under an old
generation (re-encrypt and re-apply them first): default/web/DB_PASSWORD
```

The operator's re-encrypt step (encrypt against the new public key, `relish apply`) re-records the seal at the new generation, and the finalise goes through. A secret with no seal record counts as "unknown generation", so the system fails towards *keeping* the key, the recoverable direction.

Is the record proof? No — it's the write-time assumption made explicit. Re-apply an unchanged config and the seal updates without any real re-encryption. What it catches is the case that actually eats data: finalising while a secret demonstrably hasn't been touched since the old generation.

One more rule rounds it off: **one rotation at a time.** A second `RotateSecretKey` while a read-only key still exists for the scope is refused (finalise or re-encrypt first); a duplicate delivery of the *same* rotation is recognised by its generation number and accepted idempotently. Both refusals travel as a new `CouncilResponse::Refused { reason }` variant. Like `RaftRequest`, `CouncilResponse` is serialised as self-describing JSON (serde tags variants by name), so a new variant is safe to add; the rule that bites is renaming or removing one, which would leave an old peer unable to decode it. New variant, added — not a rename in sight.

### Where the plaintext goes

Decryption is only half the story. Where does the plaintext go next? The agent decrypts every `ENC[AGE:...]` value into the instance's environment before Grill builds the OCI spec, and runc reads that spec from a file: the bundle's `config.json`. So the decrypted `DB_PASSWORD` sat on disk, in plain JSON, next to the container's root filesystem.

Two things made that a real leak rather than a theoretical one. `tokio::fs::write` creates files with the process umask, which on most hosts means 0644, so any local user could `cat` the file. And nothing ever deleted it. Stop the instance, `relish delete` the app, and the spec stayed in `bundles/<instance>/` indefinitely. Only the rootless path happened to rewrite it 0600, and only because it adds a hook to the spec after the first write.

The fix lives in a small `grill::bundle` module with three functions. `create_private_directory` made the bundle directory 0711 (and tightened one an older release left at 0755): searchable but not listable, because a container with a user namespace remounts its rootfs from inside that namespace and needs to pass through, which 0700 refused with `remount-private …: permission denied` the first time CI ran it. It's 0710 now; we'll see why in a moment. `write_spec` goes through the same `atomic_write_mode` helper the identity code uses: the temporary file gets mode 0600 *before* a single byte lands in it, then a rename swaps it into place, so there is never a moment when a readable copy exists. `remove_spec` deletes `config.json` once runc has deleted the container, along with any temporary a killed writer left behind (it holds the same plaintext). Later, `relish exec -t` added a second copy: runc sizes a terminal only from a process spec, so a terminal session writes the container's process, environment included, to an `exec-process-*.json` file in the bundle (#3334, Chapter 15). The session deletes it when it ends. A Bun killed mid-session can't, so `remove_spec` sweeps any it finds, and so does adoption, when a restarted Bun takes the running container back: the old Bun's sessions died with it.

```rust
tokio::task::spawn_blocking(move || super::super::bundle::remove_spec(&bundle))
    .await
    .map_err(io::Error::other)??;
```

The helpers are ordinary blocking `std::fs` code, so the async cleanup hands them to `spawn_blocking`. That returns a `Result` wrapped in another `Result`: the outer one says whether the blocking task itself survived (it could panic), the inner one is our I/O result. Hence the double `??`, which unwraps one layer each.

That 0711 had a hole of its own, which the November 2026 audit found (#2412). "Searchable but not listable" protects a secret file whose name nobody can guess. It doesn't protect a path everybody knows: the private overlay's upper directory is `bundles/<instance>/rootfs-upper`, and instance ids aren't secret. A container running as root writes `cp /bin/busybox /pwn && chmod 4755 /pwn`, and on the host that's a set-uid binary owned by uid 2,000,000,000 at a path any local user can reach. Run it, and you're container root's host uid: the owner of every container's writable layer and managed volume on the node. The unpacked image store had the same problem without needing an accomplice, since image layers keep their set-uid bits.

The fix is the one Docker uses for its `userns-remap` range: `/var/lib/docker` is 0710, owned by root with the remapped root's group. Container root on our nodes is host uid *and gid* 2,000,000,000, so a directory that's `0710 root:2000000000` lets runc's init (container root) pass through and stops everyone else. `close_to_other_users` in `grill::bundle` does it, and `create_private_directory` now applies it to the bundle and the bundle base above it; the image store's `rootfs` and the volumes directory get the same treatment. A rootless node has no shifted ids, its container root is the directory's owner, so there the mode is just 0700.

```rust
let mode = match container_group {
    Some(group) => {
        std::os::unix::fs::lchown(directory, None, Some(group))?;
        0o710
    }
    None => 0o700,
};
std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
```

The group changes first and the mode second, so there's no moment when the directory is open to a group it doesn't belong to yet. `lchown` takes `Option`s for both ids, and `None` leaves that one alone: the C call's `-1`, with the type saying what the magic number meant. Each function runs on every create, so a node upgraded from a release that left 0711 behind is tightened the first time it starts a container.

Loop-mounted volumes also gained `nosuid,nodev`. Together with `noNewPrivileges` (Chapter 1), a set-uid file in a volume does nothing inside the container either.

That covered only loop volumes, and a review of standby copies found the rest (#3274). A bind mount copies the flags of the mount it's taken from, so a loop volume reaches the container `nosuid,nodev`. But most volumes aren't loop images: an unsized volume is a plain directory, and a sized one on Btrfs is a subvolume, and the container's bind mount of either was plain `bind,rw`. `noNewPrivileges` still kept a set-uid binary from raising anyone, but nothing kept a device node from being opened. A volume's contents can come from anywhere: the app wrote them, a restore unpacked them from an archive, a move or a standby copy carried them from another node. The test that proved it plants a world-writable character device 1:3 (`/dev/null`'s numbers, which runc's device cgroup allows) in a managed volume from the host, and the container wrote to it.

So every managed volume is now mounted `bind,rw,nosuid,nodev` in the container, under runc and rootless runc. The options are one constant, `MANAGED_VOLUME_MOUNT_OPTIONS` (now `VOLUME_MOUNT_OPTIONS`), so the rootless test can mount with exactly what the spec builder uses:

```rust
pub const MANAGED_VOLUME_MOUNT_OPTIONS: [&str; 4] = ["bind", "rw", "nosuid", "nodev"];
```

`[&str; 4]` is an array type: four string slices, a length the compiler knows. `.to_vec()` turns it into the `Vec` the mount wants. There's no opt-out. An app that needs a device asks for it with the `devices` runtime knob, which the node has to allow, and a set-uid helper belongs in the image, where the image's signature covers it. A host-path volume keeps `bind,rw`: it's the operator's directory, allowlisted on the node, and what's in it is the operator's choice. The process runtime needs nothing, because it refuses volumes on `exec` and `script` apps.

The runc test checks both halves with one container. It copies Debian's `id` (BusyBox's drops a set-uid euid itself, and would prove nothing) into the volume as set-uid container root, and asks it for the effective uid; then it tries to write to the planted device, with `/dev/null` as the control. Before the change `id` already answered the app's own uid, thanks to `noNewPrivileges`, and the write to the device succeeded; after it, the write fails with "permission denied". The rootless test reads `/proc/self/mounts` inside the container. A user namespace may add mount flags but never clear them, so rootless runc can apply both.

Host paths followed (#3336). "The operator's choice" was weaker than it sounded: an allowlisted prefix such as `/srv/import` often covers more than anyone looked at, and whatever writes there from the node, another app, a backup restore, a sync job, decides what the container can open. So a host-path volume is now mounted `nosuid,nodev` too, and one whose directory really holds devices says so:

```toml
[app.capture]
image = "capture:1"

[[app.capture.volumes]]
path = "/dev/capture"
source = "/srv/capture-devices"
holds_devices = true
```

On the Rust side that's one more field on `VolumeSpec`, and one function that picks the options:

```rust
#[serde(default, skip_serializing_if = "std::ops::Not::not")]
pub holds_devices: bool,

pub fn volume_mount_options(volume: &VolumeSpec) -> &'static [&'static str] {
    if volume.holds_devices && volume.source.is_some() {
        &DEVICE_VOLUME_MOUNT_OPTIONS
    } else {
        &VOLUME_MOUNT_OPTIONS
    }
}
```

`#[serde(default)]` lets a config leave the field out, and `skip_serializing_if` leaves it out again when it's `false`. That attribute takes the path of a function from `&bool` to `bool`; `std::ops::Not::not` is the function behind the `!` operator, so it reads "skip when not set". The return type `&'static [&'static str]` is a slice borrowed for the whole program: both arrays are constants, so a reference to either lives forever, and the caller copies out only the strings it needs. The constant lost its `MANAGED_` prefix, since it now covers every volume.

Validation refuses `holds_devices` on a managed volume: that's the one whose contents an app, an archive or a moved copy chose. The function still checks `source` as well, so a spec that skipped validation (an old test fixture, say) gets the flags rather than losing them. The runc test runs the same container twice over a host directory in `/var/tmp` (not `/tmp`, which may be a `nodev` tmpfs, and a container's mount namespace can't clear a flag it inherited): without `holds_devices` the planted device refuses the write, with it the write succeeds. The set-uid `id` answers the app's own uid both times, because `noNewPrivileges` is still on: `holds_devices = true` brings back device nodes, not privilege. The field isn't called plain `devices` because the runtime knob of that name, a list of device paths, sits a few lines away in the same app config. A host-path `config_file` gets `ro,nosuid,nodev` with no opt-out (a config file is never a device), and the same runc test mounts one whose source is a device node, which the app can't open either time.

Why delete only the spec and not the whole bundle directory? Because the bundle also holds the instance's private overlay upper, and we promised in chapter 5 that a restart of `default__web-0` on the same image keeps its files. Removing the spec keeps that promise and still takes the secret off the disk. It also sidesteps a nasty failure mode: a `remove_dir_all` through a rootfs that is still mounted would happily delete files inside the container's view.

The tests come in two layers. The `grill::bundle` unit tests run on every development machine, including macOS where runc doesn't exist. They check the modes with `std::os::unix::fs::PermissionsExt` (an extension trait: importing it adds a `mode()` method to the standard `Permissions` type, which is how Rust exposes Unix-only details without putting them on every platform), and check that removal leaves the upper alone. The Linux runc tests then assert the same modes on a real bundle and that `config.json` is gone after `kill` and after a natural exit.

That wasn't every copy. The agent's adoption record and the runtime's own launch intent (`bundles/.intents/records/<instance>/intent.json`) also hold the full spec, because a restarted agent must compare it with the running workload before adopting it. Both are 0600 inside owner-only directories, and the adoption record goes away with the instance. The intent doesn't. Once its generation retires it stays on disk as the record that nothing owns any more, and until the same instance id started again (which may be never) it kept the decrypted `DB_PASSWORD` too.

Could we stop writing the plaintext into the intent at all? Not while the instance runs: recovery after a crash compares the spec the agent asked for with the one the runtime recorded, field by field, and a secret that changed is a different request. Once the generation retires, though, nothing can adopt or relaunch it. So retirement now cuts every environment entry down to its name before it writes the record:

```rust
pub fn without_environment_values(&self) -> OciSpec {
    let mut scrubbed = self.clone();
    for entry in &mut scrubbed.process.env {
        if let Some((name, _value)) = entry.split_once('=') {
            *entry = name.to_string();
        }
    }
    scrubbed
}
```

`split_once` returns an `Option<(&str, &str)>`: `Some` with the parts either side of the first `=`, or `None` when there isn't one. The `if let` pattern destructures the tuple in one go, and the leading underscore in `_value` tells the compiler (and the reader) we're ignoring it on purpose. `&mut scrubbed.process.env` borrows the vector mutably, so `entry` is a `&mut String` we can overwrite through `*entry`. We work on a clone because the caller's spec is borrowed with `&self`, read-only.

Why keep the names rather than empty the list? Because recovery still compares retired intents. Half a dozen places (adoption records, discovery, egress, startup cleanup, the status report) ask "was this generation launched from that spec?", and an empty environment would make an instance that set three variables indistinguishable from one that set none. Every one of those places now calls `OciSpec::matches_journal` instead of `==`:

```rust
pub fn matches_journal(&self, journal: &OciSpec) -> bool {
    self == journal || self.without_environment_values() == *journal
}
```

A live intent must be equal, as before. A retired one must be equal once the values are gone. The trick that keeps this honest is that a launched entry is always `NAME=value`. A scrubbed entry has no `=`, so a live intent can never pass for a scrubbed one, and scrubbing twice changes nothing (retiring an already retired intent is idempotent, so that matters).

The test that pins it lives in `tests/runc_intent.rs`. It builds a spec from an app whose `API_TOKEN` is `ENC[AGE:...]`, decrypts it with a stand-in decryptor, publishes and retires the intent, then walks every file under the bundle base looking for the plaintext. Before the fix it found `intent.json`. The Linux runc tests now carry a fake decrypted secret in every workload and make the same check on each instance's bundle and intent once it has stopped.

The process runtime's owner record, `owner.json`, is now reduced the same way: once its launch is retiring, retired or cancelled, `process_owner::persist` writes the spec through `without_environment_values` and drops its copy of the environment, so only the variable names stay.

### One key per namespace

Here's an awkward question. Team A and team B share a cluster, and every `ENC[AGE:...]` value in it is sealed to the one cluster key. Team B finds team A's database password in an old commit, still encrypted. Can they read it?

Not directly. But they can paste the ciphertext into one of their own apps, deploy it, and print the environment. The node decrypts whatever it's handed with the cluster key, because that key opens every value in every namespace. Encryption kept the password out of git; it did nothing to keep it inside team A.

`AgeKeyScope` has had a `Namespace(String)` variant since chapter 4, and the agent already tried a namespace's keys before the cluster's. Two things were missing. Nothing ever created a namespace key, and even if something had, the agent fell back to the cluster key whenever the namespace key didn't open a value. A boundary you can step around by sealing to the other key isn't one.

So a namespace now opts in:

```toml
[namespace.team-a]
secret_key = true
```

Why opt in rather than give every namespace its own key? Because switching changes what decrypts. Every value already sealed to the cluster key has to move, and a GitOps repo full of cluster-sealed values will fail its next deploy until someone re-encrypts them. That's a decision the operator should make on purpose, one namespace at a time.

**Who makes the key.** The obvious place is the state machine: apply the `[namespace.team-a]` write, see `secret_key = true`, generate a keypair. That would be a bug. Every replica applies every entry, and each would roll its own random key, so three nodes would hold three different "team-a keys" and agree on nothing. Raft apply has to be deterministic; we met the same rule with the CRL's clock. So the randomness happens on the leader, before the entry exists. `bun::namespace_keys` runs a loop on every node (followers do nothing, like the token sweep) that asks the local state which namespaces are waiting:

```rust
pub fn namespaces_awaiting_a_key(state: &DesiredState) -> Vec<String> {
    state
        .namespaces
        .iter()
        .filter(|(name, spec)| {
            spec.secret_key && !state.security_state.has_namespace_key(name.as_str())
        })
        .map(|(name, _)| name.clone())
        .collect()
}
```

The loop ticks every five seconds, and it doesn't clone the desired state to ask. `CouncilNode::read_desired` takes a closure and runs it against the state under a read lock, so the check borrows: `council.read_desired(namespaces_awaiting_a_key)` passes the function itself as the closure, since a plain `fn(&DesiredState) -> Vec<String>` satisfies `impl FnOnce(&DesiredState) -> T`. A quiet cluster pays for one read lock and writes nothing.

**Moving the values.** Creating the key is the easy half. The namespace's apps still carry values sealed to the cluster key, and the moment the namespace has a key of its own, those values stop opening there. The leader re-seals them: it unwraps the cluster identities, decrypts each of the namespace's `ENC[AGE:...]` values, and encrypts the same plaintext to the new public key. Age is quick, but it's still CPU work, so it runs under `spawn_blocking`, and the plaintext never leaves that call.

Then comes the part that's easy to get wrong. If the key went into one Raft entry and the re-sealed values into another, there'd be a window between them in which the namespace had a key and none of its values opened, and a leader crash in that window would leave it there for good. So both ride in the same entry, the `resealed` field on `RotateSecretKey`:

```rust
pub struct ResealedSecret {
    pub app_id: AppId,
    pub env_key: String,
    pub previous: String, // the ciphertext the leader read
    pub sealed: String,   // the same plaintext, sealed to the namespace key
}
```

Why carry `previous`? Because the leader read the apps a moment before it proposed the entry, and an apply could have landed in between. Overwriting that newer value with a re-sealed copy of the old one would silently undo someone's deploy. The state machine checks every entry before it applies any of them: the app must still hold exactly `previous`, it must live in that namespace (a namespace's key never rewrites another namespace's values), and only a namespace's *first* key may re-seal at all. Any mismatch refuses the whole entry, no key and no values, and the leader tries again on the next tick. It's optimistic concurrency, the same compare-and-swap idea as an etcd transaction, done with the data the entry already carries.

The check uses a let chain with an `Err` pattern:

```rust
if !resealed.is_empty()
    && let Err(reason) = self.check_reseal(scope, first_key, resealed)
{
    return Some(CouncilResponse::Refused { reason });
}
```

and the apply that follows uses another, `if first_key && let AgeKeyScope::Namespace(namespace) = scope`, which only binds `namespace` when the scope really is a namespace. After writing the values, it re-records the seals of every app in the namespace under the new scope, so a later cluster finalise doesn't wait on values that no longer need the cluster key.

**No fallback.** With the key in place, the decryption side gets simpler, not more complicated:

```rust
pub fn decryption_keypairs(&self, namespace: &str) -> Vec<&AgeKeypair> {
    if self.has_namespace_key(namespace) {
        self.age_keypairs_for_scope(&AgeKeyScope::Namespace(namespace.to_string()))
    } else {
        self.age_keypairs_for_scope(&AgeKeyScope::ClusterWide)
    }
}
```

One set or the other, never both. The return type is a vector of borrows, `Vec<&AgeKeypair>`: the keypairs stay where they are in `SecurityState`, and the caller can't keep the vector longer than it holds the state, which the borrow checker enforces without us writing a lifetime (elision ties the output borrows to `&self`). A value that no key in the set opens fails the deploy closed, exactly as an undecryptable cluster value always has.

Does re-sealing disturb what the previous section built for runc intents? It changes the ciphertext, not the plaintext, so the launched spec is identical before and after, and a retired intent's scrubbed copy, names only, still matches it. `resealing_keeps_the_launched_spec_and_its_scrubbed_journal_copy` pins exactly that. The stored app spec does change, though, so each app with encrypted values rolls once when its namespace opts in.

**Rotation per namespace.** `relish secret rotate --namespace team-a` and `--finalize --namespace team-a` run the same two-step dance as the cluster key, on that scope only; the state machine already scoped everything by `AgeKeyScope`, which is why it needed no change. Rotating a namespace that never opted in is a `409`, since a rotation can't do the re-seal that opting in does. `relish secret pubkey --namespace team-a` prints the key to encrypt with. Because the leader creates the key on its next five-second round, asking in the same second the namespace commits used to get the 404 meant for a namespace that never opted in. A script that threw stderr away sealed a password to an empty key (#3389). The public-key route now answers `503` with the code `secret_key_not_ready` for an opted-in namespace still waiting, and `relish secret pubkey` asks again every second for up to three rounds before it gives up with that error. Only the leader can tell "waiting for its key" from "never opted in", because a follower that hasn't applied the namespace's commit yet knows nothing of the namespace. So a node that has the namespace opted in says "not ready" itself, and one that doesn't asks the leader, with the caller's own token, and relays the answer through the same `relay_bounded_leader_answer` the job routes use, capped at 64 KiB. A node that can't reach a leader, as in an election, answers `503` with the code `leader_unavailable`, and relish waits on that code too. It waits on those two codes only: a standalone node with no council is a 503 as well, and waiting wouldn't help. An empty key from the server is an error too, never an empty line. The rotate body is now parsed with `#[serde(deny_unknown_fields)]`, because `{"namespcae": "team-a"}` used to parse as an empty request and would have rotated the *cluster* key.

Who may rotate? The maintainer's answer was: only an Admin scoped to the whole cluster, for now. An Admin scoped to team-a can't rotate team-a's key. That's stricter than it needs to be, but loosening it later is easy, and tightening it after people rely on it isn't.

**What it doesn't protect against.** Every node still holds the master key, which unwraps every namespace's private key. So the boundary stands between tenants' tokens and workloads, not between a tenant and a compromised node; a root shell on any node reads every namespace's secrets. Splitting the master key (F03b in the roadmap) is what changes that. Re-sealing also can't recall copies: a cluster-sealed value from an old commit still opens in any namespace that hasn't opted in, until you rotate and finalise the cluster key or change the secret itself. And job specs aren't stored desired state, so they're not re-sealed; a job in an opted-in namespace needs its values encrypted to the namespace key.

The tests sit at four levels:

- `sesame::types`: `a_namespace_with_its_own_key_never_falls_back_to_the_cluster_key` and its mirror for a namespace without one.
- `council::state_machine`: `a_namespaces_first_key_reseals_its_values_in_the_same_entry`, `a_stale_reseal_is_refused_and_creates_no_key`, `a_namespace_key_cannot_reseal_another_namespaces_values`, `only_a_namespaces_first_key_reseals`, and `namespace_rotation_and_finalise_leave_the_cluster_scope_alone`.
- the agent: `a_value_sealed_for_one_namespace_fails_closed_in_another`, `after_opting_in_a_cluster_sealed_value_fails_closed_in_that_namespace` (the test `security-sesame.md` §10 always listed), and the intent check above.
- the leader loop and the API: `the_leader_creates_an_opted_in_namespaces_key_and_reseals_its_values` (including its `secret.namespace_key_created` audit event, with no plaintext in it), `namespace_rotation_and_finalise_are_per_namespace_and_audited`, `only_an_unscoped_admin_rotates_a_namespace_key`, and `secret_public_key_serves_a_namespaces_own_key`.

We checked the fallback tests the cheap way: put the old "namespace keys, then cluster keys" order back and watch four of them fail.

`RotateSecretKey` grew a field and `NamespaceSpec` a flag, both in the Raft log and the snapshot, so the protocol and state generations in `src/compatibility.rs` went up by one each.

## Rotating a CA, part one: room for two

Secret rotation had a head start. `age_keypairs` was always a vector, so holding two keys for a while was a matter of marking one read-only. The CAs weren't so lucky. `SecurityState` stored them in a `Vec` too, but every reader asked for "the" CA of a role:

```rust
pub fn get_ca(&self, role: CaRole) -> Option<&CertificateAuthority> {
    self.certificate_authorities.iter().find(|ca| ca.role == role)
}
```

Push a second Node CA into that vector and `find` returns whichever happens to come first. Which one signs a node's renewal? Whichever one `push` left in front. That's the bug secret rotation had in its first version, and we weren't going to write it twice.

So a CA now knows where it stands:

```rust
pub enum CaState {
    Active,
    Retiring { until: SystemTime },
}
```

`Retiring` is an enum variant that carries a named field, like a tagged union in C where the compiler checks the tag for you. You can't read `until` off a CA without first matching that it *is* retiring, so there's no "expiry time of an active CA" for a careless caller to misread. `get_ca` is gone. In its place are two questions with different answers:

- `active_ca(role)` is the CA that signs: the newest `Active` one of the role.
- `trusted_cas(role)` is every CA a verifier should accept, active first, then any that are retiring.

```rust
cas.sort_by_key(|ca| (ca.state != CaState::Active, std::cmp::Reverse(ca.generation)));
```

Rust compares tuples field by field and `false` sorts before `true`, so the active CA leads and the retiring ones follow, newest first. `Reverse` flips the ordering of the value it wraps (we met it in chapter 1, turning a max-heap into a min-heap).

Removing `get_ca` was the point. Every caller had to choose, and the compiler listed all of them. A signer asks `active_ca`. A verifier will ask `trusted_cas`, once it can hold more than one (that's the next step, and the larger one).

### Two log entries, same shape as secrets

Rotation is two `RaftRequest`s, appended to the end of the enum like every new variant:

```rust
CaRotationBegin { role: CaRole, ca: Box<CertificateAuthority> },
CaRotationFinalize { role: CaRole, now_unix_ms: u64 },
```

The rules sit in `src/sesame/ca_rotation.rs` as plain functions over `&mut SecurityState`, and the state machine turns their errors into `CouncilResponse::Refused`. Begin checks, in order:

1. The role isn't the root. Rotating the root needs cross-signing and a new join fingerprint, and it's a later step of the plan.
2. A CA of the same role and generation already exists? Then this is a retried proposal, and it changes nothing. That's the idempotence rule from `RotateSecretKey`: the first-applied entry wins.
3. A retiring CA of the role already exists? Refused. One rotation per role at a time, because a third generation stacked on an unfinished second multiplies the ways to strand a node.
4. The new CA is exactly one generation newer than the active one, carries its wrapped key (the council has to sign with it), and is signed by the active root. The state machine checks the signature itself, so a proposal can't slip in a CA that nothing would trust.

Then the old CA becomes `Retiring { until }`. When is `until`? The longest a leaf it signed could live: a year for Node, 90 days for Ingress, an hour for Workload. We count from the new CA's `not_before` (plus the five-minute backdate every certificate gets), not from `SystemTime::now()`. A Raft entry is applied on every replica, at different moments, and a clock read inside apply would give each one a different `until`. The certificate travels in the log, so its timestamp is the same everywhere.

The same reasoning is why finalise carries `now_unix_ms`. The plan wrote it as `CaRotationFinalize { role }`, but finalise has to ask "has the window ended?", and a state machine that answers that from its own clock diverges. The proposer reads the clock once and the log carries the answer, exactly as `SweepExpiredApiTokens` does.

### Who still depends on the old CA?

Finalise drops the retiring CA, so it has to know that nothing still chains to it. For secrets we recorded the sealing generation at write time, because that's the only moment it's knowable. The Node CA has the same problem with the same answer.

Every node leaf gets its serial from a Raft entry, `ConsumeJoinTokenForIssue` on join or `AllocateNodeSerial` on renewal. So applying either now records the node's latest leaf:

```rust
pub struct NodeLeafRecord {
    pub serial: SerialNumber,
    pub ca_generation: u64,
}
```

`ca_generation` is the Node CA that's active when the serial is allocated. The signer reads the council state *after* that commit, so it signs with that CA, or with a newer one if a rotation begins in between. The record can be too old, never too new, and too old only delays finalise. The first node's leaf is the exception: `relish init` signs it without a council, so init writes its record by hand.

Finalise for the Node CA is then a filter: any node whose latest leaf has the retiring generation (or an older one) and isn't decommissioned blocks it, by name. Workload and ingress leaves aren't recorded one by one (a workload renews every half hour, and ingress serials are random), so for those roles finalise waits for `until`. Once `until` passes, it doesn't matter what the records say: every leaf the old CA could have signed has expired.

Is a record proof that the node *installed* its new leaf? No. A renewal whose answer is lost leaves a record that's newer than the leaf on disk. The node retries, because it still needs the leaf, but finalise doesn't wait for the retry. We thought the acknowledgement in part three closed this. It didn't, and "Allocated isn't installed", at the end of part three, tells how we found out and what we changed.

The tests in `ca_rotation.rs` pin each rule: the generation goes from 0 to 1, a retried begin is a no-op, a stacked rotation is refused and leaves the state untouched while another role rotates freely, a CA from a different root is refused, and finalise is refused while `node-b` still holds its old leaf, then passes once it has renewed and shown its new leaf (since #2720; before that, once its renewal was allocated). `ca_rotation_through_the_log_waits_for_every_node_leaf` in the state machine drives the same story through real log entries.

## Rotating a CA, part two: trusting both

The council could now hold two Node CAs. Every node still trusted exactly one. The mTLS listener built its `RootCertStore` from `identity.node_ca_der` at startup, the client verifier pinned that same certificate, and `LiveNodeIdentity::replace` refused any renewal whose CA differed from the one it started with. Begin a rotation, renew one node onto the new CA, and that node would be locked out of its own cluster.

So the trust became a list:

```rust
pub struct TrustSet {
    pub node_cas: Vec<Vec<u8>>,
    pub roots: Vec<Vec<u8>>,
}
```

`TrustSet::from_state` builds it from `trusted_cas`, and `NodeIdentity` carries one (it's persisted in `node.bundle.json`, now schema 3). The identity still has its own `node_ca_der`, the issuer it presents in its chain, and `validate_identity` refuses an identity whose own issuer and root aren't in its set. A node that distrusts its own chain is a node nobody can talk to.

Every node-identity check now goes through one function:

```rust
pub fn validate_node_leaf(&self, leaf: &[u8]) -> Result<TrustedChain<'_>, CertError>
```

It tries each Node CA (signature and issuer name), then each root for that CA, and returns the pair that vouched. `TrustedChain<'_>` holds two `&[u8]` slices borrowed from the set, and the `'_` is a lifetime: it tells the compiler the result can't outlive the `TrustSet` it points into. No copying, and no way to keep a dangling reference to a trust set that's been replaced. When nothing vouches, it returns the most specific error it saw, because "expired" is a lot more useful at 3am than "untrusted".

### A trust set that changes under a running listener

The CRL already had this problem and a solution: a shared handle every handshake re-reads. Trust follows the same idea, but the handle is the live identity itself:

```rust
pub enum TrustSource {
    Fixed(Arc<TrustSet>),
    Live(LiveNodeIdentity),
}
```

A verifier built from a `LiveNodeIdentity` holds the `Live` variant and asks it for the current set on every handshake. On the client side that's easy: `PinnedChainServerVerifier` is our code, so it calls `trust.current()` and then `validate_node_leaf`. The server side used rustls's `WebPkiClientVerifier`, which takes its anchors once, at build time. So `RevocationCheckingClientVerifier` now builds a fresh one per handshake from the current Node CAs and delegates to it. Two anchors is a couple of parsed certificates, and cluster connections are few and long-lived, so we didn't bother caching it. The anchors are still the Node CAs and never the roots, for the reason PKI2 gave: a workload certificate also chains to the root and also carries ClientAuth.

One wrinkle: the trait's `root_hint_subjects` returns `&[DistinguishedName]`, a slice borrowed from `self`. A set built per handshake can't lend a slice that outlives the call, so we send no hints. Our clients hold one node identity each and don't consult them.

Who changes the set? Bun's security refresh, which already copied the CRL every five seconds. It now also calls `LiveNodeIdentity::adopt_council_trust(&state)`, which persists the new set and publishes it to every listener and client built from the identity. The next handshake uses it. No rebuild, no restart.

### Only the council's word counts

`replace` used to refuse any change to the CAs. Now it accepts a different trust set only when it equals the one it's handed as the council's:

```rust
pub async fn replace(&self, identity: NodeIdentity, council_trust: &TrustSet) -> Result<(), MtlsError>
```

The renewal worker reads `council_trust` from its own replica of the council state, not from the leader's response. A response that says "also trust this CA" isn't enough by itself; the node's replicated state has to agree. If the replica lags behind the leader, the replacement is refused and the next attempt, five seconds later, goes through. `adopt_trust` refuses a set that drops the node's own issuer too, and the refresh logs that once and keeps the old set.

The cluster root stays fixed across a `replace`. Its fingerprint names the cluster, and changing it is root rotation, which comes later.

### The rest of the verifiers

- **Renewal and the internal routes.** `validate_peer` checks the presented leaf with `TrustSet::from_state`, so a node still holding an old-CA leaf can renew onto the new CA. That's the whole point of the window.
- **Join.** The join bundle and `GET /v1/cluster/ca` carry every trusted Node CA. A joiner pins all of them for the second leg, because the member it's talking to may not have renewed yet.
- **Images.** Keyless signature verification takes every trusted root and accepts the first that the chain reaches.
- **Workloads.** `ca.pem` becomes a bundle: every trusted Workload CA, then the root. A workload rotates its identity every half hour, so within half an hour of a rotation beginning every workload trusts both.
- **Ingress.** The listener is bound once, with one resolver. A `ReloadableCertResolver` wraps it, and a task watches the active Ingress CA's serial; when it changes, it builds a resolver over the new CA and swaps it in. The swap uses a `std::sync::RwLock`, not tokio's, because rustls calls `resolve` synchronously and the lock is held only long enough to clone an `Arc`.

Can you see the gap in the workload story? The new Workload CA signs from the moment the rotation begins, but a peer only trusts it after its own next rotation, up to thirty minutes later. Nodes have the same gap, measured in seconds (the refresh interval). Closing it means trusting a new CA before anything signs with it, and that belongs to the operator-facing rotation flow, where the council can wait until every node has acknowledged the new set.

The gap had a twin at the other end, and the 8-hour soak rehearsal found it ([#2758](https://github.com/reliaburger/reliaburger/issues/2758)). The soak finalises its Workload CA rotation once the hour of the retiring CA's last leaves is up, then reads every workload's `ca.pem`. Twenty of 321 reads still named the retired CA, on all three nodes, check after check. Those workloads had renewed a few minutes before the finalise, while both CAs were trusted, so their bundles held both and weren't due again for half an hour. A retired CA that a workload still trusts is exactly what finalise is meant to end.

Both ends have the same cause: a workload's trust only changes when its leaf does. So Bun now treats a changed trust set as a reason to renew. On every health tick it builds the bundle a workload issued now would get, from its view of the council's security state:

```rust
pub(super) async fn workload_trust_bundle(&self) -> Option<String> {
    let council = self.cluster.as_ref()?.council.as_ref()?;
    let state = council.security_state().await;
    let bundle = crate::sesame::trust::workload_ca_bundle(&state);
    (!bundle.is_empty()).then(|| crate::sesame::identity::ca_bundle_pem(&bundle))
}
```

The `?` after `as_ref()` works on `Option` the way it does on `Result`: if there's no cluster, or no council, the function returns `None` there and then. `bool::then` turns `true` into `Some(...)` of the closure's value and `false` into `None`, so an empty bundle (a council not seeded yet) means "nothing to judge by". `check_identity_rotation` then renews any identity that isn't due yet but whose `ca.pem` differs from that bundle, through the same signing path as an ordinary rotation. Comparing the PEM text is enough, because the leader builds each workload's bundle with the same function, in the same order.

That closes the gap at begin too: every workload soon holds a leaf from the new CA and trusts both. It isn't free. Each signing costs the leader a confirmed read of its state, a Raft write to allocate the serial and an ECDSA signature, and a rotation asks for one per running instance on every node at once. Done naively, all of them land in the same tick, every identity in the cluster ends up issued in the same second, and the half-hourly rotations after that stay in lockstep. Worse, a node whose view of the security state stopped refreshing, or whose identity files couldn't be written, would see the mismatch on every tick and re-sign every instance every second, for ever.

So a `BundleRenewals` map on the agent decides when a mismatched identity's turn comes. The first time it sees the mismatch, it gives the instance an offset into a one-minute window, from a hash of the instance id, so the same instance gets the same slot on every tick and different instances spread across the minute. An identity younger than a minute waits: it was issued against a state this node hasn't caught up with yet, or it is the renewal for this very mismatch. And after a renewal, the same instance isn't renewed for a mismatch again for five minutes. A stuck view then costs one signing per instance every five minutes, not every second. Once the bundle matches, the instance is forgotten.

The hash comes from `std::collections::hash_map::DefaultHasher::new()`. A `HashMap` normally seeds its hasher randomly per map, to resist collision attacks, but `DefaultHasher::new()` uses fixed keys, so the same id hashes to the same offset for the life of the process, which is all we need.

The agent's tests cover each part. `identity_whose_ca_bundle_the_council_no_longer_trusts_is_renewed` gives an identity a two-CA bundle, and checks that a tick renews it only once the council's bundle has dropped the retiring CA, and only once while the mismatch lasts. `bundle_renewals_are_spread_over_a_minute_and_retried_after_five` checks the spread and the retry, and `a_bundle_mismatch_waits_until_the_identity_is_a_minute_old` the age rule. The test the whole fix leans on is `the_trust_bundle_bun_compares_with_is_the_one_the_leader_signs_with`. It has a real leader sign an identity through the agent's own signing path before a Workload CA rotation, after its begin and after its finalise, and checks the bundle Bun compares with is the one the leader handed out each time. If those two ever drifted apart, every identity would look out of date on every tick.

### The tests

`tests/suite/ca_trust_rotation.rs` runs real TLS handshakes over an in-memory pipe, through the same live builders Bun uses:

- `nodes_on_the_old_and_new_node_ca_authenticate_each_other_both_ways` puts one node on an old-CA leaf and one on a new-CA leaf, both trusting both CAs, and checks every listener against every client, bound and unbound, in both directions.
- `a_leaf_from_an_untrusted_node_ca_is_refused_both_ways` tries a leaf from a Node CA the cluster never announced and one from another cluster, as client and as server.
- `a_new_trust_set_reaches_a_running_node_without_a_restart` builds a listener before the rotation, watches it refuse a renewed peer, installs the council's new set with `adopt_council_trust`, and watches the *same config object* accept it. Then it reloads the identity from disk to check the set survives a restart.
- `replace_accepts_only_the_councils_trust_set` covers the rule above, including the refusal to drop the node's own issuer.

The ingress swap has its own test in `wrapper::tls`, which handshakes against a listener, swaps the resolver, and sees the next handshake present the new certificate.

## Rotating a CA, part three: the operator signs

Parts one and two gave the council room for two CAs and taught every verifier to trust both. Nothing made a new CA yet. That needs the root, and the root key isn't on the cluster: `relish init` wrote it only into the backup the operator keeps (chapter 4). The maintainer's decision was to keep it there. So who signs the new intermediate?

The answer is the oldest trick in PKI. The cluster makes the new key pair and sends a certificate signing request (a CSR: "here's my public key, please certify it"). The operator signs it on their own machine with the root key from the backup, and sends back only the certificate. The new private key never leaves the cluster. The root key never reaches it.

```text
relish ca rotate --role node --root-backup prod-root.age
```

### Prepare: a key that waits

The first call is `POST /v1/ca/rotation/prepare`. The leader generates a P-256 key, wraps it with the master key exactly as `relish init` wraps an intermediate's, and builds a CSR for it:

```rust
pub fn create_intermediate_csr(
    role: CaRole,
    wrapping_ikm: &[u8],
) -> Result<(Vec<u8>, WrappedKey), CaError>
```

Where does the key live while the operator types their passphrase? We could have kept it in the leader's memory. Then a leader election between prepare and begin loses it, and the operator's carefully signed certificate certifies a key nobody has. So it goes through Raft, in a third log entry:

```rust
CaRotationPrepare {
    role: CaRole,
    generation: u64,
    csr_der: Vec<u8>,
    private_key_wrapped: WrappedKey,
},
```

Applying it stores a `PendingIntermediate` in `SecurityState`, one per role (asking again replaces it, in case the operator lost the CSR), and allocates a serial from `next_serial`. The serial matters more than it looks. `validate_peer` checks the CRL for the leaf, the Node CA *and* the root, by serial, so an intermediate whose serial collided with a revoked certificate would revoke itself. Letting the council pick it means it can't collide. The answer carries the serial, the CSR and the fingerprint of the root that must sign it. Prepare refuses the same things begin does: the root, a role that's already mid-rotation, and a generation that isn't the active one plus one.

### Sign: only the public key counts

On the operator's side, `relish` opens the backup with R3's code, which checks the root's fingerprint against the one the council just sent. Another cluster's backup is refused before its key is ever used. Then:

```rust
pub fn sign_intermediate_csr(
    csr_der: &[u8],
    role: CaRole,
    cluster_name: &str,
    serial: SerialNumber,
    root_key_der: &[u8],
    root_certificate_der: &[u8],
) -> Result<Vec<u8>, CaError>
```

It takes the CSR's public key and nothing else. The name, the path length of zero, the key usages and the five-year lifetime are the ones every intermediate of that role gets, from the same `intermediate_ca_params` that `relish init` now uses. A CSR can't ask for more than an intermediate is allowed. The certificate is also clamped to the root's lifetime, by the same `bound_leaf_validity` that keeps a node leaf inside its issuer.

### Begin: does the certificate answer the question?

`POST /v1/ca/rotation/begin` carries the certificate back, and the leader checks it before proposing anything, in `intermediate_from_signed`. Is there a CSR waiting for this role? Does the certificate certify *that* key? Does it carry the allocated serial? Is it a CA certificate, signed by the active root?

The key comparison is where we met a small Rust surprise:

```rust
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::FromDer as _;

let (_, request) = X509CertificationRequest::from_der(&pending.csr_der)?;
```

Without the second `use`, `from_der` doesn't exist. It's a method of the `FromDer` trait, and in Rust a trait's methods are only callable where the trait is in scope. Go has no equivalent (methods belong to the type), and in Python they'd just be there. The `as _` imports the trait without binding its name, which says "I want the methods, not the name". The compiler's error message even suggests the import, which is more than most languages manage.

Once the certificate passes, it becomes a `CertificateAuthority` with the pending wrapped key and the pending generation, and the leader proposes part one's `CaRotationBegin`. Applying it clears the pending CSR. From that moment both CAs are trusted and new leaves come from the new one.

### Closing the gap from part two

Part two ended on a gap: the new CA signs from the moment the rotation begins, but a node only trusts it after its next security refresh. Renew a node in those few seconds and a peer that hasn't refreshed yet refuses its new leaf.

The fix is to ask. Every node's renewal worker now checks its own replica of the council state every five seconds. Once its live identity holds exactly the trust set the state describes, it tells the leader:

```rust
pub struct TrustAcknowledgement {
    pub compatibility: Compatibility,
    pub node_ca_fingerprints: Vec<String>,
}
```

`POST /v1/cluster/trust-ack` is a node-to-node route, authenticated by the node's TLS client certificate like renewal. The leader doesn't take the node's word for which generation it trusts: it refuses unless the list contains every Node CA the council trusts, and then records the active generation in the node's `NodeLeafRecord::trust_generation` through a fourth log entry, `AcknowledgeNodeTrust`. A late, older acknowledgement never moves the record backwards. A node seen for the first time (a join) starts out acknowledging the active CA, because its join bundle carried the whole set.

### Renewing early, in order

Node leaves live a year and renew at the midpoint. Waiting six months for the rotation to finish isn't a plan, so nodes renew early, and `early_renewal_due` decides when:

1. Nobody moves until every live node has acknowledged the new trust set. That's the gap closed.
2. Then the nodes go one at a time, in node-id order. Each waits until every node before it holds a leaf from the new CA.
3. A node that's stuck mustn't hold the rest up forever, so each node also has a slot: `EARLY_RENEWAL_STAGGER` (a minute) per place in the order, counted from when the new CA was made. When its slot comes, it goes anyway.

Why one at a time, when renewal swaps credentials without restarting anything? Because if something about the new CA is wrong, we'd rather find out on one node than on all of them at once. The order comes from the `BTreeMap` the council keeps the records in, which iterates sorted, so every node computes the same order from its own replica without asking anyone.

The slot arithmetic has a small type puzzle in it. `Duration::saturating_mul` takes a `u32`, and a node's place is a `usize`:

```rust
let place = u32::try_from(earlier.len()).unwrap_or(u32::MAX);
now >= started + EARLY_RENEWAL_STAGGER.saturating_mul(place)
```

Rust never converts between integer widths behind your back (C would truncate silently, Go makes you write a conversion that can still wrap). `try_from` returns a `Result`, and a cluster with more than four billion nodes earlier in the order gets the largest slot rather than a panic.

### Finalise, for real

Part one's finalise already refused while a node's latest leaf came from the retiring Node CA. It now also refuses, by name, every live node that hasn't acknowledged the new trust set, and tells the operator to decommission a node that's gone for good rather than wait for it. Workload leaves move by themselves within their hour (a workload renews every half hour), and part two's resolver reload re-mints ingress certificates from the new CA, so for those roles finalise keeps part one's rule and waits out the window. We didn't track workload and ingress leaves one by one to shorten that; an hour is short, and the ingress window is the honest one until R7 states the grace policy.

### The tests

Every refusal has a unit test in `ca_rotation.rs`: prepare refuses the root, a rotation in progress and a skipped generation, and allocates nothing when it refuses; a certificate is refused without a pending CSR, for another key, with another serial, from another root, and for another role; an acknowledgement is refused from an unknown node and for a generation the council doesn't have; finalise is refused until every node acknowledges. `nodes_renew_early_one_after_another_once_all_trust_the_new_ca` and `a_stuck_node_delays_the_next_one_only_by_its_slot` pin the ordering. In `ca.rs`, a CSR signed by the root chains to it and its certificate carries the key the cluster wrapped (we sign a node leaf with it to prove it), and a key that isn't the root's doesn't chain. `ca_cmd.rs` signs a real `relish init` cluster's CSR with its backup and refuses another cluster's backup by fingerprint.

The test that matters most is in `tests/cluster_gossip.rs`, run by `make test-cluster`. `rotating_the_node_ca_moves_every_node_while_mtls_traffic_keeps_flowing` starts three nodes whose Raft and reporting run over mTLS, with the renewal worker, the renewal API and the trust refresh that Bun runs. Each node serves an app replica on a required-mTLS listener built from its live identity, and every node calls every other one ten times a second, with a fresh handshake each time. Then it rotates the Node CA through the real API, signing the CSR with a root backup. It checks that the nodes move in order, that finalise is refused until they have, that the trust set shrinks to the new CA on every node afterwards, that Raft still replicates, that every replica answers with the id it started with (nothing restarted), and that not one request failed.

It failed three times in its first nine runs, and not because of the rotation. A watcher task recorded the order in which nodes moved by polling every 50 ms, and the test sometimes checked the order the instant the last node moved, before the watcher's next poll. The fix was to wait for the watcher too. A test that's flaky for its own reasons teaches you nothing about the code, so it's worth running a new cluster test in a loop before you trust it.

### The connection that outlived its CA

That test had a blind spot, and the cluster found it for us (#2713). Its app traffic built a client with `pool_max_idle_per_host(0)`, a fresh handshake per request, so every request checked the leaves in force at that moment. Bun's own clients don't work like that. The placement reconciler polls the leader every two seconds through a pooled `reqwest` client, and a pool keeps a connection open for as long as it's being used. A TLS handshake checks the client's certificate once, when the connection opens. When a node renews, its live identity presents the new leaf on the *next* handshake, but the connection it pooled an hour ago still carries the old one.

During the rotation that doesn't matter, because both CAs are trusted. Finalise retires the old one, and from then on the leader's placement handler, which re-checks the connection's leaf against the council's trust set (`validate_peer`), answered 403 to every poll on that connection. A 403 doesn't close anything, so the node kept reusing the connection, kept failing, and 60 seconds later its view lease lapsed. It then routed only to its own backends, and a node with none answered 503 for up to two minutes. Even the leader lost touch with itself, since it polls its own API like everyone else.

There were two places to fix it. The client could drop its pool whenever its identity changes, but `reqwest` has no call that empties a pool, and Bun builds a cluster client in half a dozen places. The server already looks at the leaf on every request, so we fixed it there. `refuse_stale_tls_peer`, the API router's outermost layer, used to refuse only the leaves of decommissioned nodes. Now it also checks the leaf against the council's current trust set, and when nothing vouches for it any more, it answers:

```rust
(
    StatusCode::FORBIDDEN,
    [(axum::http::header::CONNECTION, "close")],
    "this connection's client certificate is no longer trusted; reconnect with the current one",
)
    .into_response()
```

A tuple of a status, an array of header pairs and a body converts into a response through axum's `IntoResponse` trait: axum implements the trait for tuples whose first part is a status and whose last is a body, so the compiler checks the shape for us. The status is the 403 the handlers further in would have given anyway, so nothing that tells a refused identity from an accepted one changes. What's new is `Connection: close`. hyper closes the connection once it has written the response, and the client won't return it to its pool. The node's next poll opens a fresh connection, its handshake presents the new leaf, and the node has lost one poll out of the thirty in its lease.

We first tried 421 Misdirected Request ("this connection can't answer that, another one might"), which describes the situation better. Five tests that hand the router a certificate from another cluster, and expect it refused with 403, disagreed: to the layer, a leaf from a CA that was retired a second ago and one from a CA it never trusted look the same. Keeping 403 kept their meaning, and the header does the work.

The middleware reads both things it needs, whether the node is retired and the trust set, from one `read_desired` call, then checks the signatures after the read has returned, so it doesn't hold the state machine's lock while it verifies them.

`a_connection_pooled_before_a_renewal_is_replaced_once_its_node_ca_is_retired` in `tests/suite/node_renewal.rs` reproduces this below the cluster: the real API router behind `serve_router_over_tls`, a node's pooled cluster client, a renewal, and a finalise. Before the fix, every poll after finalise answered 403.

### One connection is never just one

That fix held through the fast soak passes. The 8-hour rehearsal found what it missed. The soak's job checker asks about six job runs at once, and it asks the first node, a follower, which forwards each request to the leader. The soak finalised a Node CA rotation 22 seconds after starting it, and before its next check, all six of those requests came back 403. Every node logged 403s from the leader in the second of the finalise. The checker doesn't retry a 403, since a refusal is an answer, so the run failed.

Can you see why? A pool doesn't hold one connection per peer. It holds one per request that was in flight at the same time, because HTTP/1.1 sends one request at a time on a connection. Six concurrent forwards meant six pooled connections to the leader, every one of them opened before the follower renewed. `Connection: close` retires a connection only after it has refused a request, so after finalise each of the six refused exactly one: all six of the follower's next requests. The follower relayed each 403, faithfully, to its caller. Placement polls go through the same pool, one every two seconds, so in a quieter moment they use up the stale connections first. That's most likely how the fast passes got away with it.

So the client had to stop sending requests with the old leaf after all. `reqwest` still has no call that empties a pool, but it doesn't need one: a new `Client` comes with a new, empty pool. `ClusterHttp`, the bundle of scheme, client and service token that every node-to-node call goes through, now has a constructor that follows the node's live identity:

```rust
#[derive(Clone)]
enum Clients {
    /// One client for the life of the value.
    Fixed(Client),
    /// A client rebuilt from the live identity each time its leaf changes.
    Live(Arc<LiveClient>),
}

struct LiveClient {
    identity: LiveNodeIdentity,
    crl: CrlHandle,
    default_bearer: Option<String>,
    built: Mutex<(SerialNumber, Client)>,
}

impl LiveClient {
    fn client(&self) -> Client {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        let serial = self.identity.snapshot().serial;
        if built.0 != serial {
            match build_live_cluster_http_client(
                &self.identity,
                self.crl.clone(),
                self.default_bearer.as_deref(),
            ) {
                Ok(client) => built.1 = client,
                Err(error) => diag!("cluster http: kept the previous client after a leaf renewal: {error}"),
            }
            built.0 = serial;
        }
        built.1.clone()
    }
}
```

`LiveClient` remembers which leaf, by serial, it built its client for. When a renewal has moved the identity on, the next caller builds a new client and swaps it in. `ClusterHttp::client()` used to return `&Client`, a borrow of the one client it held, and now it returns a `Client` by value. That's cheap: a `reqwest::Client` is a handle around an `Arc`, so cloning one copies a pointer and bumps a count, and every clone shares the same pool. It also means the old pool doesn't vanish under a request using it. A request in flight holds its own clone, and the old pool, with its stale connections, is freed when the last clone is dropped.

The serial is read after the lock is taken, not before. Read before, a caller that saw the old serial could wait for the lock while another caller built the new client, then find the serials differ and build again, throwing away a pool already in use. Two smaller Rust points. The lock is a `std::sync::Mutex`, not tokio's, because `client()` is a plain synchronous function and the lock is never held across an `.await`. And `lock()` returns a `Result`: if a thread panicked while holding a standard mutex, the mutex is *poisoned*, and `lock()` returns `Err(PoisonError)`. A pair of a serial and a client can't be left half-written, so `PoisonError::into_inner` takes the guard anyway instead of passing the panic on.

The catch is that a caller has to ask for the client per request. The placement reconciler used to take one at startup and keep it for its whole life, along with its pool, so its retirer now borrows the `ClusterHttp` instead. Bun's cluster client and its registry forwarder, which had been sending the `registry leader refused proposal: 403` lines in the same second, both use `ClusterHttp::live`. The server's 403 with `Connection: close` stays, as the backstop for a client we haven't thought of.

`no_request_is_refused_after_finalise_when_the_pool_outlived_a_renewal` in `tests/suite/node_renewal.rs` sends six polls at once before the renewal, after it and after finalise, through a live `ClusterHttp` and through a client built once, the way Bun's was. The live one must get six 200s every time. The one built once must get at least one 403 after finalise; if it didn't, the test's setup would have left no stale connection behind, and the first assertion would prove nothing. The cluster test now polls the leader from every node through `ClusterHttp::live`, four requests at a time, throughout the rotation, and fails if a single poll is refused.

That left one pool with the old habit. Bun's registry client, which the Pickle peer-to-peer pulls, the replica copies the leader asks for and the heal loop all share, was built once at startup with `build_live_cluster_http_client` and kept for the life of the node (#2770). It never caused a 403. The Pickle router isn't behind `refuse_stale_tls_peer`, and it authorises node-to-node writes by the service token, not by the certificate. So after finalise its stale connections went on working, carrying a leaf that no trusted CA vouched for. Nothing failed, which is exactly why it had to change: once a rotation retires a CA, nothing in use should still depend on it.

There were two ways to fix it. Put the Pickle router behind the same stale-peer check, so its stale connections get refused and replaced, or build the registry client from the live identity, so it drops its pool like the cluster client does. We took the second. The first would turn a quiet stale connection into a refused image pull or replica copy, which the caller would have to retry, and the cluster client had just shown how a pool full of them becomes six failures at once. The second never sends the old leaf at all, and it reuses `LiveClient` as it is.

There was one wrinkle. The registry client sends the service token on every request as a default `Authorization` header, because the P2P code calls `reqwest` directly rather than going through `ClusterHttp::get`. A client rebuilt after a renewal with no header would have swapped a leaf problem for a 401. So `ClusterHttp::live_with_default_bearer` stores the token in `LiveClient` and builds every client, the first and each one after a renewal, with it. `ClusterHttp::live` is now that constructor with no token. `ClusterSource` and `ReplicaClient` hold the `ClusterHttp` and take a client per pull or copy, and the heal loop takes one per tick. `the_registry_client_drops_its_pool_when_the_node_renews` in `tests/suite/node_renewal.rs` polls through the client handed out, with no bearer of its own, six at a time. The placement route checks both the leaf and the token, so six 200s after finalise show the new pool carries the new leaf *and* the token. Built once, as before, the same client got six 403s.

Four things went into the Raft log, the snapshot and a node-to-node body (`PendingIntermediate`, `trust_generation`, two `RaftRequest` variants and the acknowledgement), so the protocol and state generations in `src/compatibility.rs` went up by one each.

### Allocated isn't installed

Fixing #2713 meant reading finalise closely, and that turned up a second hole (#2720), one no run had hit yet. The council records a node as moved when it *allocates* the renewal's serial. `issue_renewal` writes `AllocateNodeSerial`, signs the leaf and sends it back, and only then does the node install it. If the answer is lost, or the node crashes before `LiveNodeIdentity::replace` saves the leaf, the record says "new CA" while the node holds only its old leaf. The trust acknowledgement doesn't help: it says which CAs the node *trusts*, not which one signed the leaf it *holds*. So finalise could pass, retire the old CA, and leave that node with a leaf nobody trusts. It couldn't connect, and it couldn't renew either, because renewal checks the leaf too.

There were two ways out:

1. **Finalise waits for proof.** The node shows the leader its new leaf, and finalise counts only the nodes that have.
2. **A stranded node can still renew.** The renewal route accepts a leaf from the retired CA.

The second one recovers more cases, a node that was switched off right through finalise among them. But a Node CA is rotated, among other reasons, because its key may have leaked. If renewal still accepted that CA's leaves, whoever held the leaked key could mint a leaf for any node and renew it onto the new CA, which defeats the point of rotating. We could pin the stranded node's exact old public key, but then the council keeps per-node state about old leaves *and* a retired CA it must never otherwise trust. That's as much new state as the first option, for a weaker guarantee.

So we took the first. A node already proves things to the leader: its trust acknowledgement is an mTLS request, and the renewal worker's client opens a fresh connection for every request (`pool_max_idle_per_host(0)`), so the leaf on that handshake is the one the node holds now. The leader was already checking that leaf's chain. Now it also notes *which* trusted Node CA signed it, and carries that generation in the log entry:

```rust
AcknowledgeNodeTrust {
    node_id: String,
    generation: u64,
    leaf_generation: u64,
},
```

Applying it raises the node's new `NodeLeafRecord::installed_generation`, and never lowers it. Finalise's "who still depends on the old CA?" filter reads `installed_generation` now, not the allocation's `ca_generation`. On the node, `trust_acknowledgement_due` fires in one more case: the live leaf's generation is newer than the record's `installed_generation`, which is the case about five seconds after a renewal lands. A node whose answer was lost still holds an old leaf, so `early_renewal_due` stays true for it and it renews again. Nobody has to step in.

The leader doesn't take the node's word for the generation, just as it doesn't for the trust set. `leaf_generation` comes from the certificate on the handshake, which only the holder of the leaf's private key can present. A node that's gone for good holds finalise up, as it already did for the trust acknowledgement, and the refusal says to decommission it. A node seen for the first time starts with `installed_generation` equal to the CA that signs its leaf: a join whose answer was lost leaves the node with no leaf at all, so there's nothing for finalise to strand.

The ordering in `early_renewal_due` still reads the allocation, not the proof. Waiting for proof there would make each node wait one more acknowledgement for the node before it, and the ordering only exists so that not everyone moves at once. Finalise is where being wrong costs something.

`finalise_is_refused_while_an_allocated_renewal_is_not_installed` in `ca_rotation.rs` and `a_lost_renewal_response_holds_finalise_until_the_node_presents_its_new_leaf` in `tests/suite/node_renewal.rs` both failed before the fix. The second uses a real council: the node renews, the test throws the answer away, and finalise passed. Now finalise is refused, naming the node; the node renews again, acknowledges with its new leaf, and finalise passes.

The new field changes the Raft snapshot and the `AcknowledgeNodeTrust` entry. 0.4.0 had already bumped both generations for its first format change, so this one adds a line to that release's list in `src/compatibility.rs` and bumps nothing.

## Certificate revocation

Sometimes you need to revoke a certificate before it expires. A node gets compromised, a workload's key leaks, or you rotate a CA. The Certificate Revocation List (CRL) tracks which serial numbers are no longer trusted.

The CRL lives in `SecurityState`, replicated through Raft:

```rust
pub struct Crl {
    pub entries: Vec<CrlEntry>,
    pub version: u64,
    pub updated_at: SystemTime,
}

pub struct CrlEntry {
    pub serial: SerialNumber,
    pub issuer: CaRole,
    pub revoked_at: SystemTime,
    pub reason: String,
}
```

When the council leader processes a `RevokeCertificate` command, it appends an entry and bumps the version. Any node can read the CRL from `council.security_state()` and check whether a peer's certificate serial appears in the list.

The check itself is simple:

```rust
pub fn check_crl(serial: SerialNumber, crl: &Crl) -> Result<(), CertError> {
    if let Some(entry) = crl.entries.iter().find(|e| e.serial == serial) {
        return Err(CertError::Revoked { serial, reason: entry.reason.clone() });
    }
    Ok(())
}
```

CRLs are small (one entry per revoked cert, most clusters have few revocations). They propagate through Raft replication, so all council members have the same CRL. Worker nodes read it from their assigned council parent.

The CRL carries one more list: retired node identities. `relish decommission-node` adds a permanent tombstone for the node's name, so the name, its Raft id and its old certificates are never accepted again. Permanent means nothing removes one, and the list is capped at 65,536 (`MAX_RETIRED_NODES`) so it can't grow without bound. At the cap every further decommission is refused with "retired identity limit reached". That's the right answer, since forgetting a tombstone silently would let an old disk rejoin as an old node, but for a long time nothing told the operator the wall was coming ([#2375](https://github.com/reliaburger/reliaburger/issues/2375)). A cluster that autoscales workers and decommissions each one on scale-in walks towards it at fifty a day for three and a half years, then stops being able to retire nodes at all.

Now `relish council status` prints `Retired: 3 of 65536 node identities`, from a `retired_identities` field each node's council status carries, and `relish wtf` raises `council-retired-identities-nearly-full` from 90%. We kept the tombstones permanent and didn't add expiry: a retired certificate stops mattering once it expires, but the name-reuse half of the rule never does. If a real cluster gets near the cap, raising it is the simpler answer. The apply paths that check a registry report or a join against the list still scan it; at a few hashes per name that's cheap until there are thousands of retirements, so we left it.

### Wiring the CRL into TLS handshakes

For a long time `check_crl()` had exactly one caller: its own tests. Making revocation real meant getting it into the TLS handshake path, and that surfaced three problems worth walking through.

First, a design choice. rustls's `WebPkiClientVerifier` can enforce revocation natively, but it wants DER-encoded X.509 CRL files. We could generate those with rcgen — except every rebuild would need the Node CA private key (an unwrap of Raft-held material), plus a signing and expiry lifecycle for an artifact whose source of truth is already replicated and instantly fresh. So instead the verifiers share a `CrlHandle`, an `Arc<RwLock<Crl>>` that every handshake re-reads and a background ticker refreshes from `SecurityState`. Note it's `std::sync::RwLock`, not tokio's: rustls verifier traits are synchronous, and the critical section is a `Vec` scan. The "never `std::sync::Mutex` in async code" rule is about holding locks across `.await` points; there are none here.

Second, a bug the old tests couldn't see. Our node certificates are signed by the Node CA *intermediate*, but the original config builders presented only the leaf and trusted only the Root CA. WebPKI can't build that path — every real handshake would have failed. The old tests only *constructed* configs, so they passed for months. The rewritten tests run actual handshakes over an in-memory `tokio::io::duplex` pipe, and the builders now present `[leaf, node-ca]`.

There's a related wrinkle on the client side. Peer nodes are dialled by gossip IP and their certificates carry no DNS SANs, so rustls's default hostname verification would reject every peer. The client uses a custom `PinnedChainServerVerifier` instead: validate the presented certificate against the *pinned* cluster CAs, check the CRL, skip the hostname. The property we need is "this peer holds a valid, unrevoked Node CA certificate", and that's exactly what it checks — no more, no less.

Third, the one the new tests caught on their first run. `crl_updates_apply_to_new_handshakes_without_rebuilding_configs` revokes a client's serial through the shared handle, reconnects, and expects a refusal. It got a success. TLS 1.3 session resumption: the client had a ticket from its first connection, and a resumed session skips client-certificate verification entirely. A freshly revoked node could have reconnected forever on old tickets. The server config now disables resumption (`NoServerSessionStorage`, zero tickets) — cluster connections are few and long-lived, so paying for a full handshake each time is nothing next to a revocation that doesn't revoke.

### How fresh is "the current state"?

Every security check in this chapter starts the same way: read `SecurityState` out of the Raft state machine, then decide. Which raises a question we skipped: whose copy?

`security_state()` reads the *local* applied state. Every node has one, followers included, and it's usually current. "Usually" is doing the work. Raft commits an entry once a quorum has it; a given follower applies it whenever replication reaches it. And a leader that's been partitioned away doesn't find out it's no longer leader until it tries to talk to a quorum. So there's a window — normally milliseconds, longer during an election — where a node will hand you a `SecurityState` that's missing a `RevokeCertificate` the cluster has already committed.

For most readers that's fine, and saying so precisely is the useful part:

- The CRL refresh ticker is advisory by construction. It copies the list every five seconds, so it's *already* up to five seconds stale by design. A replication round doesn't change the character of that.
- The join-token pre-check is a fast-fail. The decision that counts is `ConsumeJoinTokenForIssue`, a Raft write, and a write is linearizable whether you like it or not — it either commits through a quorum or it doesn't. A stale pre-check can only wave through a request that the commit then refuses.

Signing a workload certificate is different. That read *is* the decision: it pulls the CA material and the revocation list, and what comes out the other side is a valid certificate. A deposed leader serving it from stale local state mints credentials against a CA the cluster has moved past. So that path uses a different accessor:

```rust
pub async fn security_state_linearizable(
    &self,
) -> Result<Arc<SecurityState>, CouncilError> {
    self.raft.ensure_linearizable().await
        .map_err(|e| CouncilError::ReadFailed(e.to_string()))?;
    Ok(self.local_security_state().await)
}

async fn local_security_state(&self) -> Arc<SecurityState> {
    self.state_machine
        .read_desired(|state| state.security_state.to_arc())
        .await
}
```

`ensure_linearizable` checks with a quorum that this node is still the leader and has applied everything committed. On a follower it fails, and on a deposed leader it fails, which sounds like a limitation and is actually the entire point. The alternative isn't a fresh answer — followers can't produce one — it's a stale answer presented as authoritative. Returning an error says "I can't prove this is current", and the caller can forward to the leader or refuse.

The general shape is worth keeping: a read whose staleness only costs you a retry can be local, a read that *is* the security decision has to prove it's current, and the two should be different function names so you can't pick the wrong one by accident.

The listing above isn't the one we first wrote. That one ended with `self.state_machine.desired_state().await.security_state`: copy the *whole* desired state, every app spec, the image catalogue and the task arrays, then keep one field and drop the rest ([#2436](https://github.com/reliaburger/reliaburger/issues/2436)). `security_state()`, `security_state_confirmed()` and `manifest_catalog()` all did it, and they sit on busy paths: twice per workload certificate signed, every signed-image launch, every apply, and the council reconciler on every node every two seconds.

`read_desired` was already there for this. It takes a closure and runs it against the state while holding the read lock:

```rust
pub async fn read_desired<T>(&self, read: impl FnOnce(&DesiredState) -> T) -> T {
    read(&self.inner.read().await.state)
}
```

The closure gets a `&DesiredState`, a borrow, and whatever it returns must not borrow from it: `T` has no lifetime tying it to the state, so the compiler won't let a reference escape past the unlock. You decide inside the closure exactly what to copy out. The reconciler, which only wants the retired names, now copies those names and nothing else.

What should the security accessors copy out, then? Nothing, it turned out. Since the state's big collections became copy-on-write ([chapter 2](02-finding-friends.md#all-or-nothing-without-copying-everything)), each sits behind an `Arc`, and `to_arc()` hands out another pointer to the same allocation. So `security_state()` now returns an `Arc<SecurityState>` without copying a byte. Callers barely changed: `security.crl` and `security.trusted_cas(...)` work through the `Arc` by auto-deref. The ones that did change were moving a field *out*, like `council.security_state().await.api_tokens`, which you can't do through a shared pointer; they now say `.api_tokens.clone()`, which makes the copy visible where it happens. A reader that holds its `Arc` while a security write applies makes that write copy the security state once, which is the price of not holding the lock.

A test-only counter in `CouncilStateMachine::desired_state` pins it: `reading_one_field_never_copies_the_whole_desired_state` calls every accessor and a membership change, and checks the counter didn't move. It moved by one per call before.

## Egress DNS resolution

Apps can restrict outbound connections to specific destinations via `[egress] allow = ["api.stripe.com:443"]`. The initial resolution happens at deploy time using synchronous DNS. But hostnames can change IPs.

We added an async re-resolution function that uses `tokio::net::lookup_host()` instead of blocking `ToSocketAddrs`. The agent can call this periodically (e.g. every 5 minutes in the health tick) to detect IP changes and update the BPF egress maps.

The key difference from the sync version: it doesn't block the tokio runtime, so it can run alongside health checks and identity rotation without stalling the event loop.

### Actually enforcing it

For a long time that resolution went nowhere. The parser worked, the async re-resolver worked, `egress_to_bpf_entries` built the map entries — but nothing wrote them to the kernel, so `[egress] allow = […]` was a comment. Wiring it in raises one genuinely new problem: **which cgroup?**

The eBPF `connect4` hook, when it sees a non-VIP destination, asks `bpf_get_current_cgroup_id()` — the cgroup of whichever process is calling `connect()` — and looks that id up in `egress_enabled_map`. If enforcement is on for that cgroup, the destination must be present in `egress_map` or the connection is refused. So the userspace side has to know each instance's cgroup id, and it has to be *the same number the kernel will produce*.

Notice the "non-VIP". A connect to a service VIP never reaches the egress check: `route_vip` applies the view lease, any Smoker fault and namespace isolation (with the service's `allow_from`), rewrites the address and returns. So an app with `allow = ["api.stripe.com:443"]` can still call `redis.internal` without listing it, as long as isolation lets it. Connect to one of Redis's instances at its container address, though, and the hook runs `real_destination_denied` and then the allowlist, which doesn't name it, so that connect fails with `EPERM`. That's on purpose. An allowlist answers "where may this app go outside the cluster's services?", and a service already has a policy saying who may call it. Making every caller list the services it uses would mean two lists to keep in step, and a container address on a list goes stale the next time the scheduler moves the instance. The cost is that an allowlist alone doesn't confine an app inside the cluster: what stops it calling a service is that service's namespace and `allow_from`. The manual didn't say so until the network soak (#2676) tripped over it and #2685 asked for the sentence.

On cgroup v2 that number is the inode of the instance's cgroup directory. We read `/proc/<pid>/cgroup` — the `0::<path>` line is the v2 path — join it under `/sys/fs/cgroup`, and `stat` the directory. Its `st_ino` is exactly what `bpf_get_current_cgroup_id()` returns. (This is our first time reaching for `MetadataExt::ino()` — the Unix-specific extension trait that exposes the raw inode number that portable `std::fs::Metadata` hides.)

The rest is bookkeeping. When an instance reaches Running, the agent resolves its cgroup id, resolves the allowlist (DNS off the event loop via `spawn_blocking`), writes an `egress_map` entry per destination, and flips `egress_enabled_map` for the cgroup. When the instance stops, it clears the enable flag *and* deletes each allow entry. We first shipped this skipping the delete, reasoning that a fresh cgroup always gets a unique id so stale entries are inert — but the kernel *recycles* cgroup ids, and a future instance that lands on a recycled id would inherit a departed workload's allowlist. So now we scrub both.

Two subtleties took a second pass to get right, and both were the same shape of bug: enforcement that silently isn't there.

**Rolling redeploy.** The fresh-deploy path programmed egress. The rolling-redeploy path — which creates replacement instances inline, for speed — quietly didn't, so every *redeployed* workload ran with no egress rules at all. A workload you never redeploy is enforced; the moment you ship a new version, enforcement evaporates. Fresh deploy, rolling replacement and crash restart now share the same create → program → start contract. Post-start networking only refreshes service and namespace-firewall maps. If a restart has no trustworthy cgroup path, Bun refuses it. Refusing has a catch, though: by then the replacement container already exists. Bun stops it before marking the instance failed, and if that stop fails it doesn't pretend otherwise. The instance goes back through the ordinary "restart failed, cleanup owed" path, so the next pass retires the container instead of leaving it behind with nobody responsible for it.

**Failing closed.** The original code bailed on the first error — DNS didn't resolve, a map write failed — and returned having enforced nothing. That's *fail-open*: the instance runs with unrestricted egress, the exact opposite of what `[egress] allow` asked for. Now, once we know egress is configured and eBPF is loaded, we enable enforcement *first* (an enabled flag with no allow entries denies everything) and only then open destinations one at a time. A failure anywhere after that point leaves the cgroup denying all egress, and the periodic re-resolve fills the allowlist back in once DNS recovers. Deny-by-default is only a safe default if the failure path defaults to it too. This contract starts when you declare an allowlist; an app with no `[egress]` block still has unrestricted egress. The cluster-wide default from the design remains future work.

Two honesty notes. First, this is eBPF-only. A build without the feature, a non-Linux host, or a runtime that can't join a prepared cgroup now refuses `[egress]` before it creates a workload. The old warning-and-continue path was honest in its log message but wrong in its outcome. Second, verifying this needs the kernel. The `egress_denied_by_default_allowed_when_listed` test in `tests/ebpf.rs` runs in the Lima VM: it loads the real programs, allows a single `127.0.0.1:port` for a fresh cgroup of the test's own, and asserts that listed TCP and UDP destinations work while unlisted ones fail with `EPERM`. As with the connect rewrite in Chapter 3, `EPERM`, not `ECONNREFUSED`, is what a BPF `return 0` becomes.

That "fresh cgroup" is a correction (#919). The egress tests used to enforce on the cgroup of the test process itself, because that's whose connects `bpf_get_current_cgroup_id()` sees. Under nextest, though, every test process starts in the runner's cgroup, so while an egress test had its policy on, every other test running at that moment was held to it too. The eBPF tests run one at a time, but tests from other groups don't, and a loopback load process in the Lima VM got `EPERM` until we moved it to a scope of its own. It only ever failed closed, so it couldn't hide a bug. It could fail an innocent test, though. Now each egress test does what the product does per workload: it creates a cgroup under `/sys/fs/cgroup`, enforces on that cgroup's id only, and connects from a child of the test binary (the `egress_probe_process_fixture` subprocess) that writes its own pid to `cgroup.procs` before it opens a socket. A drop guard removes the cgroup when the test ends, pass or fail. Each test also connects to its denied destination from the runner's cgroup while the policy is on, and expects that to work. All four failed that check before the fix.

### An allowlist that can't resolve its own names

Here's a fun one. Deploy an app with `allow = ["api.stripe.com:443"]` and watch it fail to reach Stripe. Not because the allowlist is wrong: because the app can't *look up* `api.stripe.com`. Workloads resolve through the node's DNS responder, at the runc gateway on port 53, and that address wasn't on the list. So `getaddrinfo` came back `EPERM`: glibc connects its UDP socket first, so connect4 refused it, and musl sends unconnected datagrams, so sendmsg4 did. `.internal` names failed the same way. The whitepaper had promised that allowlists "implicitly permit DNS" all along.

The fix is one function, `implicit_destinations`, and the discipline to call it everywhere an allowlist is built. It returns the node's resolver on port 53 (the maps don't distinguish UDP from TCP, so that covers both), and the agent chains it into the union it programs for every enforced cgroup. Bun learns the resolver's address when it binds the responder, before any recovery reprograms an allowlist. Without `[dns]` there's no responder, so there's nothing implicit to allow, and the manual says to list your resolver yourself. `egress_allowlist_still_resolves_dns` checks both halves in the Lima VM: the agent programs the resolver into an app's allowlist, and the kernel then lets UDP and TCP through to it while still refusing an unlisted destination.

### The IPv6 bypass

Here's an uncomfortable question we had to ask about all of the above: what happens when the workload calls `connect()` on an IPv6 socket?

The answer, for longer than we'd like to admit, was "nothing". The policy lived in the `cgroup/connect4` hook, which the kernel only invokes for IPv4 connects. The parser made it worse: DNS results were filtered to A records, so even the allowlist itself quietly threw away the AAAA half of a dual-stack service. Put together, a v4-only allowlist wasn't a policy. It was a suggestion — any workload with an IPv6 route could reach anything it liked, over v6.

The fix has three parts. The parser now keeps AAAA records and accepts explicit v6 entries (`[2001:db8::1]:443` — brackets required, because in `2001:db8::1:443` you can't tell the port from the last address group). A new `cgroup/connect6` program mirrors the enforcement logic against an `egress6_map`. And the v4-mapped form gets special handling: a dual-stack socket connecting to an IPv4 server goes through *connect6* carrying `::ffff:a.b.c.d`, so the hook unwraps the mapped address and judges it against the v4 policy. Miss that and you've just built a third door.

There's a policy decision hiding in the failure mode. If the kernel refuses to attach connect6 (it shouldn't, the hook predates our 5.7 minimum, but hardware surprises you), what do you do with an app that has an allowlist? Loading "degraded" and enforcing v4-only means shipping the exact bug we just fixed. So the agent refuses the deploy instead: an allowlist you can trivially bypass isn't enforced, and we'd rather say so at deploy time than pretend. The scheduler receives that same live capability, but the pre-start agent check remains the final boundary in case its view is stale. The Lima test `v4_only_allowlist_no_longer_bypassed_over_ipv6` pins the regression: the same v6 connect that used to succeed must now come back `EPERM`.

### The UDP bypass

Fixing both address families still left another door. An unconnected UDP socket calls `sendto()` or `sendmsg()` with a destination on every datagram. It doesn't call `connect()`, so neither connect hook sees it. A compromised workload could send arbitrary UDP traffic despite a perfect-looking dual-stack capability.

The kernel has matching cgroup hooks for this exact case. `onion_sendmsg4` and `onion_sendmsg6` now use the same exact-address and CIDR maps as the connect programs. The node capability is true only when all four hooks are live. This distinction matters because “the eBPF programme loaded” is too vague to schedule against; a security capability has to name every path it closes.

### CIDR entries and LPM tries

`allow = ["10.0.0.0/8:5432"]` used to be an error ("CIDR notation not yet supported"). The reason is structural: `egress_map` is a hash map, and a hash map can only answer exact-match questions. "Is 10.1.2.3 inside 10.0.0.0/8?" is not a lookup, it's a prefix match.

Kernels solved this long ago for routing tables: `BPF_MAP_TYPE_LPM_TRIE`, a longest-prefix-match trie. Its key is `{ u32 prefixlen; u8 data[] }` — you insert `10.0.0.0` with a prefix length, and a lookup with a full-length key returns the entry with the longest matching prefix. On the Rust side aya exposes this as `LpmTrie<_, K, V>`, with keys built via `Key::new(prefix_len, data)`. The `K` here is just `[u8; 12]` — a plain byte array, because the trie matches raw bits and we want full control of their layout.

Why 12 bytes? Our tries are per-cgroup, so the key data is the cgroup id (8 bytes) followed by the address (4 for v4, 16 for v6), and the prefix length is `64 + cidr_prefix`: the cgroup id is always fully matched, then the address prefix. One trap: the trie compares bytes from the front, so both sides must serialise the cgroup id identically. We write it big-endian on both sides — the C hook byte by byte, the Rust side with `to_be_bytes()`.

Ports don't prefix-match, so they live in the value: a fixed array of up to eight allowed ports the hook scans (a BPF-friendly bounded loop). And longest-prefix matching has a sharp edge — with `10.0.0.0/8:443` and `10.1.0.0/16:80` both configured, a connect to `10.1.2.3:443` matches only the more specific /16 entry and would be denied, even though the /8 allows it. Userspace fixes this at programming time: `merge_cidr_ports` folds the ports of every enclosing prefix into each more specific entry, so the single entry the trie returns carries the union. It's a pure function, tested on macOS; more than eight merged ports on one prefix is a config error, reported at deploy time rather than mis-enforced at runtime.

The parser grew the matching syntax: `10.0.0.0/8:443` and `[2001:db8::/32]:443`, prefix lengths bounds-checked per family. A network address with host bits set (`10.1.2.3/8`) is rejected with the normalised form in the error message — silently reinterpreting a typo'd firewall rule is how you allow things nobody asked for.

The Lima test for all this allows `127.0.0.0/8` on one port and checks that a second listener, inside the same /8 on another port, is refused. It later failed once in CI: the "unlisted" connection went through. Was the trie leaking ports? No. The test bound its listeners on `127.0.0.5:0` and `127.0.0.6:0`, and port 0 means "kernel, pick one". The kernel picks per address, so nothing stops it handing both listeners the same number. In the Lima VM that happened once in 20,000 pairs of binds. When it does, the rule really does allow the second connection, and the hook is right to let it through. Bind the second listener on the allowed port on purpose and the one-in-thousands failure becomes five out of five. The fix belongs in the test: `listener_avoiding_port` binds again if it gets the port to avoid, and it keeps the colliding listener open while it does, so the kernel can't hand out the same port twice. A test that depends on "a different port" has to make sure the port is different. It can't leave that to the kernel.

### Closing the start window

One more gap, and this one is about *time* rather than address families. Enforcement was programmed after `start`: the agent needed a pid to find the instance's cgroup id, and a pid needs a running process. But the connect hook treats "cgroup not in `egress_enabled_map`" as "no policy, allow everything". So every instance began life with a window — process running, maps not yet written — in which it could connect anywhere. A malicious image doesn't politely wait for your enforcement to arrive; the first thing in `ENTRYPOINT` runs inside that window.

The obvious fix is "program the maps before start", which immediately raises the question the pid used to answer: what's the cgroup id of a process that doesn't exist yet? Our runc runtime deliberately uses `runc run` (create, start, wait and delete in one child — it's the only way the runc CLI hands you the exit code), so there's no created-but-idle container to inspect either. The answer turned out to be pleasingly simple: the cgroup id *is* the inode of the cgroup directory, and nothing says the runtime has to be the one that creates that directory. The agent now does `create_dir_all` on the instance's `cgroupsPath` itself, stats the inode, programs the enforcement flag and allow entries against it, and only then lets the runtime start the workload — which joins the existing directory, inode untouched. Create → program → start. The window is gone.

Failure handling is strict because we still *can* refuse: if the maps can't be programmed, the created container is removed and the deploy fails, rather than starting a workload ahead of its policy. (A transient DNS failure is gentler: enforcement goes on with an empty allowlist, deny-all, and the re-resolver fills it in.) A `Grill` method, `honours_cgroup_path()`, gates the whole path. Root-mode runc says yes. ProcessGrill and Apple Container say no because they don't place workloads into our cgroup tree, and rootless runc can't promise ownership of it. Those runtimes now reject policy-bearing workloads. There is no safe post-start window, documented or otherwise.

Proving the ordering in a test is neat: the Lima test deploys through a mock grill whose `pid()` returns `None`, so the post-start path *cannot* have programmed anything. If the enforcement flag is set for the cgroup directory's inode after the deploy, only the pre-start path can have put it there.

### Sweeping against kernel truth

Everything so far maintains the maps *transactionally*: deploy writes, stop deletes. But the kernel's map state and the agent's in-memory picture can still drift — Bun restarts and adopts running workloads, a transient map write fails, an unclean shutdown leaves entries behind for cgroup ids the kernel will happily recycle.

So the agent now treats the kernel as something to *reconcile against*, not just write to. Every one-second tick checks all four live hooks and every expected enforcement flag. A missing flag gets one immediate rewrite and verification. If a hook vanished, the map can't be read, or verification still fails, Bun stops the affected workload. It also reports the capability and keeps the affected app as incident evidence after the process has stopped. The node stays unready until all four hooks recover, which forces the scheduler to re-plan elsewhere. Keeping a process alive and hoping the 60-second sweep repairs its security boundary isn't recovery. It's a window.

The slower `[ebpf] sweep_interval_secs` pass still does the housekeeping: state belonging to no live instance is scrubbed across all four maps plus the flag, and every live binding's entries are rewritten. It does *not* install a policy late for an adopted process. An adopted policy-bearing workload whose original policy didn't survive in the kernel (see "Surviving the agent's death" below) has already run ahead of anything Bun could now write, so the one-second check stops it and the scheduler replaces it cleanly. A sweep with nothing to do logs nothing. You only hear from it when it found drift, which is exactly when you want to hear from it.

### A refused deletion hasn't happened

Freeze a kernel map with `BPF_MAP_FREEZE` (after which the kernel rejects every write from userspace) and ask Bun to retire a container. Our first answer was embarrassing. The map helper did `let _ = map.remove(&key)`, which throws away the `Result`, so it reported success. The agent then forgot the binding and deleted the adoption record. The operator saw a clean retirement while the old entry sat in the kernel, waiting for the cgroup id to be recycled. `Result` is marked `#[must_use]`, so Rust made us *write* `let _ =` rather than silently dropping it, which is more than C would have done. But the compiler can't know whether ignoring that error is fine. Here it wasn't.

Every delete now goes through one small function:

```rust
fn deletion_result(result: Result<(), aya::maps::MapError>) -> Result<(), FirewallMapError> {
    match result {
        Ok(()) | Err(aya::maps::MapError::KeyNotFound) => Ok(()),
        Err(aya::maps::MapError::SyscallError(error))
            if error.io_error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}
```

Two bits of `match` syntax appear here. The `|` in the first arm is an *or-pattern*: either a successful delete or "no such key" counts as the entry being gone, so retrying a delete that already worked is harmless. The `if` after the second pattern is a *match guard*: the arm only matches when the condition also holds. Anything else, a frozen map or a permission error, goes back to the caller through `error.into()`, which converts aya's error into ours via a `From` implementation.

The callers had to change too, because a helper that returns an error doesn't help if the caller drops it. The agent now works out what the policy *should* be without the retiring instance, but keeps the old binding until the kernel confirms every write and delete. Only then does it forget the binding, remove the identity directory and delete the adoption record. The reconciler that keeps the namespace firewall in sync records a key *before* writing it and forgets it only after a confirmed removal, so a failed write can't leave an entry that nobody remembers. Allow rules come out before namespace identities, so a half-finished cleanup never leaves a source with grants but no namespace.

Addresses follow the same rule. With the backend map frozen, Retire used to stop the old container first and then fail to remove its VIP entry. Runc released the container's IP, a new, unrelated container got it, and a request to the old VIP came back HTTP 200 from the stranger. Stop, Retire and rolling replacements now confirm the backend is withdrawn *before* they stop the runtime. The same goes for grants that name a service as their destination: before a VIP can be reused, every firewall entry pointing at it goes.

```rust
pub fn delete_destination_firewall_state(
    bpf: &mut aya::Ebpf,
    destination_app_id: u32,
) -> Result<(), FirewallMapError> {
    for key in list_firewall_keys(bpf)? {
        if key.dst_app_id == destination_app_id {
            delete_firewall_entry(bpf, key)?;
        }
    }
    Ok(())
}
```

It reads the keys from the kernel rather than from the agent's cached set. A cache isn't proof of what's in the map.

### Both ends of a rule need the right identity

A firewall rule says "this source may reach that destination", and we had both halves subtly wrong.

The destination id used to be a hash of the service name. So `permitted/database` and `private/database` shared an id, and a rule allowing one allowed both; the physical test connected to both happily. The id is now the service's allocated VIP as an integer, `u32::from(vip.0)` (Rust's standard `From` conversion from an IPv4 address). VIP allocation already resolves collisions between namespaced services, so the firewall inherits that decision instead of inventing another hash.

The source side had three holes. First, under Runc there's a launcher process on the host that watches the container, and we were looking up *its* cgroup, while traffic comes from the container's. `Grill::workload_cgroup` now asks the runtime for the container's own init process and checks it's in the cgroup we requested. Second, sources were taken from the service catalogue, so a worker that only makes outgoing calls, and advertises no port, never got a namespace identity. Sources now come from verified workload cgroups, and the agent publishes a workload's source policy before it lets the workload (or a job) start: the same create, program, start ordering as egress. Third, init containers. When the first of two init containers exited, Runc removed the shared cgroup; recreating the same path gave it a new kernel id, and the old entries no longer applied to anything. The agent now reruns the pre-start policy step after every init container. Each init container also gets its own instance id (`default__web-0__init-0`) and stays owned until its exit is observed, so a failed init can't be retired while it's still running.

### Surviving the agent's death

Kill Bun with SIGKILL while a container keeps running. Is its allowlist still enforced? Our first test said no. The loader's file descriptors kept the programs attached to the cgroup, and when the kernel closed those descriptors on process death, it detached the programs. The container carried on with no policy at all.

The fix is *pinning*: placing a BPF object in bpffs, the kernel's BPF filesystem, so a path holds a reference and the object outlives the process. You have to pin both the maps (the policy data) and the links (the attachments that enforce it); pinning only one half gets you nothing. On rootful Runc with eBPF, Bun loads through an owned loader that pins everything under a private directory, `/sys/fs/bpf/reliaburger-<hash>`, and keeps a small manifest on normal disk saying which cgroup it belongs to. A new Bun reopens the pinned maps, checks their layout, and swaps its fresh programs onto the existing links without ever detaching them:

```rust
pub(super) fn replace_link(fd: &OwnedFd, new_program: RawFd, old_program: RawFd) -> io::Result<()> {
    let input = UpdateAttributes {
        link_fd: fd.as_raw_fd() as u32,
        new_program_fd: new_program as u32,
        flags: BPF_F_REPLACE,
        old_program_fd: old_program as u32,
    };
    // SAFETY: all three descriptors are held by the caller for this syscall.
    // The initialised repr(C) input matches Linux's link_update attributes.
    let result = unsafe {
        nix::libc::syscall(
            nix::libc::SYS_bpf,
            BPF_LINK_UPDATE,
            &input,
            std::mem::size_of_val(&input),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
```

This is a raw `bpf(2)` syscall, so it's `unsafe`: the compiler can't check what the kernel does with the pointer we pass. `UpdateAttributes` is `#[repr(C)]`, which tells Rust to lay the fields out in declaration order, exactly as the kernel's C struct expects (by default Rust may reorder them). `OwnedFd` is a file descriptor that closes itself when dropped, and `as_raw_fd()` borrows its integer for the call without giving up ownership. `BPF_F_REPLACE` makes this a compare-and-swap: if the link no longer runs `old_program`, the kernel refuses, so we can't overwrite a change we didn't expect.

The two halves go through different code. The maps are aya's job: the loader is told which directory the pins live in (`EbpfLoader::default_map_pin_directory`), and for each map the C object marks as pinned by name it reuses the pin of that name or creates one there. Before aya 0.14 this method was called `map_pin_path`. That name now belongs to a different method, one that pins a single named map at an exact path, so the rename is one the compiler catches rather than one that quietly changes where pins go. The links are ours, in the raw syscalls above. When we wrote this, aya couldn't turn a cgroup socket-address attachment into a pinnable link at all. Aya 0.14 added that conversion, but its link update is internal to its XDP and TC code, so it still can't do the compare-and-swap on our pinned cgroup links, and that is the whole point. So the dependency bump changed one method name and left the pin and unpin paths alone. That matters, because a stale pinned program set once wedged every VIP connect in our VM.

Keeping the kernel state alive is half the job. After a restart Bun also has to know *which workload* each piece of policy belongs to. Otherwise the next health check sees a protected workload with no binding and stops it, or a sweep mistakes the retained policy for an orphan. So before programming any policy, the agent writes a record to a private checkpoint: the instance, its original launch spec, its allowlist, its namespace identity, its cgroup id and the kernel's boot id. The cgroup id stays in the record after the runtime deletes the cgroup, so cleanup can remove the right map entries without guessing from a missing directory. The boot id stops a cgroup number from a previous boot being mistaken for the same number today. The resolved IP addresses are deliberately left out (`#[serde(skip)]` on that field): they're a DNS answer, not policy, so recovery resolves the recorded allowlist again, keeping enforcement on (deny everything) in the meantime. Each record stays in the file, marked `Retired`, until the identity files and adoption record are gone too, so a crash between those steps doesn't look like a lost checkpoint. And if a checkpoint write fails, Bun refuses further policy changes until a restart re-reads the file, because it can't know whether the old contents survived.

On recovery, a surviving workload keeps running only if its original cgroup, boot id, hooks and enforcement flag all check out. Anything that doesn't match is refused rather than swept. We'd rather stop a workload than guess who owns a kernel entry.

That rule stopped every host app on a node, every time Bun restarted, and no test noticed for two months (#3202). A host `exec` or `script` app on rootful cgroup v2 runs in a cgroup of its own, so the agent binds that cgroup to the app's namespace before it starts, as it does for a container. On recovery, the agent asks the runtime for the workload's cgroup id, `Grill::workload_cgroup`, and compares it with the one in the record. The runc runtime answered. The process runtime didn't: it never implemented the method, so it got the trait's default, `Ok(None)`, and `None` never equals a recorded id. So adoption refused the binding, stopped the app and failed Bun's start. systemd started Bun again, and the second start came up clean, with the app gone and the scheduler placing it again. The 0.4.1 rehearsal's soak found it, because its new controller lane was the first long-lived host app to be running when Bun restarted.

Why didn't the tests? Every recovery test used `MockGrill`, which answers whatever cgroup id the test configures, whatever the runtime. A default method in a trait is convenient, and it's also a promise the compiler won't make you keep: a type that forgets to override it still compiles.

Now `ProcessGrill::workload_cgroup` asks the launch's owner whether it's still running, checks in `/proc/<pid>/cgroup` that the workload is in its instance's own cgroup (the leaf check from #3086), and returns that directory's inode, which is the id the kernel reports for the workload's sockets. It answers only once the gate has reported its handover. The owner records the launch as running a moment before its gate joins the cgroup, so in that window `/proc` still shows the owner's cgroup. Reporting that as an error made the namespace firewall skip its whole sync for a tick, so the runtime answers "no cgroup yet" instead, as it does for a launch that hasn't started, and the sync goes on with the node's other apps. A refusal from the cgroup check now names the instance too, as adoption's other refusals do. The regression test, `a_restarted_agent_adopts_a_live_host_app_bound_to_its_namespace`, gives the agent the runtime pair `bun` builds, with a real owned host process and real eBPF, aborts it and checks the restarted agent adopts the app with its process still alive.

Pins outliving Bun has a cost, and it bit us in December 2026 (#3025). Stopping Bun cleanly leaves its pins in place on purpose: that's how the next start finds its policy. The manifest that says who owns them lives in the data directory. So a Bun whose data directory is deleted afterwards, as a test or a reinstall does, leaves hooks on the root cgroup that nothing owns, and they keep seeing every connect on the host. The pin directory's name is a hash of the data directory, so Bun can't work back from the name to the owner and check that it's gone. What it can do is notice. At start-up it lists `/sys/fs/bpf` and warns about every `reliaburger-*` directory that isn't its own, with the command to remove it. One Bun per host is the normal case, so a foreign set is almost always an orphan. But a test host can run two, so Bun warns and leaves the pins alone. Removing the directory drops the pinned links' last reference, and the kernel detaches the hooks. `foreign_pin_directories` is the testable part, a plain directory listing, so its unit tests use a temporary directory, not bpffs.

These tests need a real kernel, so they run in the Lima VM: frozen maps, a loader killed mid-connection, real Runc stepping through two init containers. They cover the interruptions we could stage, not a power cut at every possible instant.

## What we learned

**A JWT is three base64url segments, not a dependency.** We minted OIDC tokens in about 30 lines using `ring` (which we already had for Ed25519) and `base64`. Pulling in a JWT crate would have added a dependency and its transitive tree to encode `header.claims.signature`. When the format is this simple and you already own the crypto, write the 30 lines.

**Short-lived certificates need a grace period, or availability suffers.** One-hour workload certs keep the blast radius of a stolen key tiny. But a strict one-hour expiry means a council outage at the wrong moment kills every workload. The four-hour grace period is the release valve: security from the short lifetime, availability from the grace window. You usually can't have one property for free; here we paid for it with a few lines of rotation-state logic.

**Keyless signing fell out of a format coincidence.** The workload identity keypair `rcgen` generates is PKCS#8 DER, which is exactly what `ring::signature::EcdsaKeyPair::from_pkcs8` wants. No conversion, no glue. We didn't design that — we noticed it, wrote a test to prove it (`sign_with_workload_identity_keypair`), and got keyless image signing almost for free.

**The registry accepts everything; the scheduler enforces trust.** Putting signature enforcement at *schedule* time rather than *push* time means a missing signature never breaks your CI pipeline. Unsigned images land in Pickle and simply sit there, visible but unschedulable. Pushing the policy check to the latest possible moment kept two concerns from tangling.

**Sign what the server decided, not what the requester asked for.** Our CSR signer checked that the expected SAN was present, then signed the requester's SAN list wholesale — smuggled names included. Any signing service faces this shape of bug: validation that inspects the request and then signs the request anyway. The safe pattern takes only the public key from the request and rebuilds everything else from server-side expectations.

**Credential lifecycles must be derivable from disk.** Rotation schedules that lived only in agent memory reset (or vanished) on every restart; identity directories keyed by app instead of instance meant replicas overwrote each other's keys. Both fixes are the same idea — the instance is the unit of identity, and its on-disk directory is the source of truth for what it holds and when it rotates.

## Tests

Like Chapter 4, this is crypto, so it's almost all pure functions and almost all unit tests — nothing here needs root, a network, or a second node. But Phase 10 is also where the *lifecycle* tests live, the ones that drive a feature end to end through the `sesame` library.

### Unit tests

Image signing (`src/pickle/signing.rs`) is the clearest example of testing a security property through its negatives. Alongside `sign_and_verify_round_trip`, the suite asserts the *failures*: `verify_keyless_wrong_digest_fails`, `verify_keyless_wrong_ca_fails`, `verify_external_key_untrusted_fails`, `verify_external_key_wrong_digest_fails`. A signature scheme that only proves "a valid signature verifies" proves nothing; the value is in "a tampered digest, a foreign CA, or an untrusted key all fail". There's also `sign_with_workload_identity_keypair`, the test that nails down the PKCS#8 coincidence above. The identity and OIDC modules (`sesame/identity.rs`, `sesame/oidc.rs`) carry their own unit tests for CSR creation, SAN validation, JWT minting and verification, and the rotation state machine — including the hostile ones: `smuggled_csr_sans_are_not_signed` and `one_hour_certificate_window_is_exact_not_calendar_dates` (with `check_validity_accepts_fresh_and_rejects_expired_workload_cert` pinning the window through an injected clock).

The per-instance lifecycle has its own regression suite spread across the layers it touches: `identity_mount_source_is_per_instance_not_per_app` (OCI spec), `two_replicas_of_one_app_get_distinct_identity_dirs_and_keys` (the overwrite bug), `deploy_prepares_and_stop_removes_per_instance_identity_dirs` and `rolling_redeploy_leaves_only_live_instances_identity_dirs` (agent lifecycle), and `adoption_restores_identity_and_rotation_schedule_from_disk` plus `adoption_sweeps_orphaned_identity_dirs` (restart safety). The tmpfs backing itself only shows up under Linux as root, so `identity_dir_is_tmpfs_backed_under_root` self-skips elsewhere and runs in the Lima rig. On the rotation side, the state machine's verify-before-retire behaviour is pinned by `finalize_refused_while_a_secret_is_sealed_under_an_old_generation`, `finalize_succeeds_after_secrets_re_encrypted_under_the_new_generation`, `concurrent_second_rotation_refused_until_finalised`, `same_generation_rotation_retry_is_idempotent`, and the compatibility fixture `legacy_secret_without_generation_metadata_blocks_finalize`; the API tests assert the refusals surface as `409`s.

Token rotation is tested at three layers, and the tests came first. In `sesame/token.rs`, `the_old_secret_works_inside_the_grace_period_and_stops_after_it` drives `validate_token_at` with an injected `now` either side of the grace end, so no test sleeps for a day; `a_second_rotation_ends_the_first_old_secret` and `the_old_secret_never_outlives_the_old_expiry` pin the edges, and `admin_tokens_are_exempt_from_the_default_lifetime` pins decision 6. In `sesame/auth.rs`, `a_session_opened_with_the_old_secret_ends_with_its_grace_period` shows the principal doing the session work. And `bun/api/token_tests.rs` goes through the real router and a one-node council: the old secret works and the new one works at once, a zero-grace rotation ends the old secret *and* its dashboard session, the `[permission]` spec still binds the rotated token, the last Admin can rotate itself, a `token.rotated` event names the caller without ever containing the new secret, a token created without a lifetime gets 90 days, a name with a spec needs `--inherit-permissions`, a created token works at once on a node that runs no refresh at all, a revoked one stops at once there, and a join token for a retired node is refused without a secret. In `tests/suite/api_tokens.rs`, `a_token_created_through_a_follower_works_on_both_nodes_at_once` runs two real API servers on an in-memory council, each with its own token store and neither refreshing, so the only way the secret can work on the follower is the install we just wrote; its neighbours cover a leased create, a refusal coming back unchanged and a request that was already forwarded. The same fixture drives the other three writes: a rotation with and without grace, a revoke (`a_token_revoked_through_a_follower_stops_working_on_both_nodes_at_once` is the test the whole section exists for), a join token, refusals, an Admin secret only the follower knows, which the leader turns away, and a silent leader, where each route's `504` has to name what it may have cost. Two tests put a learner behind the follower's API and cut it off from replication with the in-memory router's `partition`: a learner never campaigns, so it goes on naming the leader, and that's what a lagging node looks like. In `src/bin/bun.rs`, `a_refresh_that_read_before_a_revoke_leaves_the_store_alone` replays the race by hand. On the `wtf` side, `a_token_expiring_within_fourteen_days_is_a_warning` and `an_admin_token_older_than_ninety_days_without_an_expiry_is_a_warning` feed the pure diagnosis engine a fixed snapshot.

### Integration tests — the lifecycles

One integration file drives whole features through the library, no running agent required:

- **`tests/suite/security_integration.rs`** is the lifecycle suite: `join_token_single_use_enforced` and `join_token_expiry_enforced` (the loop we left open in Chapter 4), `secret_rotation_dual_key_window` and `secret_rotation_finalize_drops_old_key` (the dual-key window), and `crl_revoked_cert_rejected` / `crl_valid_cert_allowed` / `crl_empty_allows_all` (revocation).

There used to be a second, an `identity_demo` binary whose tests walked through the SPIFFE story stage by stage and printed as they went. We deleted it in July 2026. It read like a tour, but it checked nothing the unit tests in `sesame` didn't already check, and a test file that looks like coverage while adding none is worse than no file.

### Running them

No gating, since crypto needs only a CPU:

```sh
cargo test --lib sesame pickle::signing               # unit tests
cargo test --test suite security_integration::        # token / rotation / CRL lifecycle
```

## Trust the image, or don't run it

The first version of image trust worked in the demo and leaked in the corners. Three corners, actually. We went back and closed each one, and the shape of the bugs is worth your time because they're the classic ways a security check quietly stops being one.

### Fail closed, not open, on workers

Here's the check that gated a deploy under `require_signatures`:

```rust
async fn enforce_image_signature(&self, spec: &AppSpec) -> Result<Option<String>, String> {
    if !self.trust_policy.require_signatures {
        return Ok(None);
    }
    let Some(council) = self.cluster.as_ref().and_then(|c| c.council.as_ref()) else {
        return Ok(None); // ← no council? allow it.
    };
    // ... verify against the cluster root CA ...
}
```

Read that `let Some(...) else` again. It's Rust's let-else: bind `council` if the handle is there, otherwise run the `else` block, which must diverge (here it returns). Handy for the happy-path-or-bail pattern. And it bailed the wrong way. No council handle meant "return `Ok(None)`", which the caller reads as *allowed*. So a node without a local council handle skipped verification entirely and deployed whatever you gave it, signed or not.

Who has no council handle? Not the voters (they run one). Not the non-voter workers in a cluster either (every clustered node runs a `CouncilNode` and replicates the state machine through Raft, catalogue and CA included). The one node that genuinely can't reach the verification material is a *standalone* node with no cluster at all. And that's exactly the node this code waved through. Turn on `require_signatures`, run single-node, and the policy you asked for silently doesn't apply.

The fix is one word longer than the bug: refuse.

```rust
if spec.image.is_none() {
    return Ok(None); // a process workload has no image to verify
}
let Some(council) = self.cluster.as_ref().and_then(|c| c.council.as_ref()) else {
    return Err(format!(
        "image {} requires a signature but this node has no cluster trust state \
         to verify it against (require_signatures is enabled)",
        spec.image.as_deref().unwrap_or("<none>")
    ));
};
```

If you can't prove the image is signed, you don't get to run it. A process workload (no image) has nothing to verify, so it still passes. Notice what this *didn't* need: no new field in `DesiredState`, no trust projection distributed over Raft. The trust anchors already reach every clustered node through the identity bundle. The only node missing them is the one that should refuse anyway. The smallest correct change was the fail-closed default, not a distribution mechanism.

### A partial chain check is no check

Keyless verification checked that the leaf was signed by the first intermediate, and that the last cert chained to the root. Everything in between? Unchecked. If your chain is `leaf → intermediate → root`, that's fine by accident, there's nothing in between. But present `leaf → evil → intermediate → root` and the old code verifies `leaf→evil`'s two ends and never asks whether `evil` was signed by `intermediate`. A chain is only as strong as its weakest link, and we weren't checking most of the links.

The rewrite validates *every* adjacent pair, plus three things the old code skipped entirely:

```rust
// Every adjacent link's signature AND issuer binding, chaining to the anchor,
// with every cert valid at `at`.
crate::sesame::cert::validate_chain_at(chain, root_ca_cert_der, at)?;

// The leaf must be authorised to sign artefacts, not just exist.
crate::sesame::cert::check_code_signing_eku(leaf_cert_der)?;

// The leaf must certify the identity the signature claims.
if let SigningMethod::Keyless { identity, .. } = &sig.method {
    let sans = crate::sesame::cert::subject_uri_sans(leaf_cert_der)?;
    if !sans.iter().any(|s| s == identity) {
        return Err(/* claimed signer identity not in the leaf */);
    }
}
```

The **EKU check** matters more than it looks. Extended Key Usage is the CA saying what a certificate is *for*. An mTLS workload cert carries `ServerAuth`/`ClientAuth`; a code signer carries `CodeSigning`. Without this check, any workload's mTLS cert could vouch for any image, because it chains to the same root. We now demand the leaf actually be a code-signing cert. The **issuer binding** is path-building: it checks each cert's issuer distinguished name equals its parent's subject, so a valid signature over a swapped-in intermediate with a colliding key still gets caught. And the **identity binding** ties the leaf's SPIFFE SAN to the identity the signature declares, so a genuine cert for workload A can't sign in the name of workload B.

We didn't reimplement any of the chain logic. `validate_chain_at` loops `verify_signature` and `check_validity_at` (the same helpers Phase 4's mTLS uses) over the chain with an injected clock, so a test can assert "this expires in exactly one hour" by moving the clock, not by sleeping.

Writing the issuer-binding check flushed out a real latent bug, by the way. The build-signing path reconstructed the Workload CA's distinguished name from a `cluster_name` string the caller passed. When that string didn't match the CA's actual name, the signed leaf carried the wrong issuer DN. Nobody noticed because the old verifier never compared DNs. The fix reads the issuer straight off the real CA certificate (today with `ca::issuer_params_from_der`) instead of trusting a string. The stronger check found the weaker code.

### Constraining the JWT

OIDC verification checked the signature and `exp`. That's it. No issuer, no audience, no algorithm, no `iat`. A token minted for one audience replays against another; a token that declares a weaker algorithm gets trusted on its say-so. This path has no production caller yet, so this is defence-in-depth, hardening it *before* we wire it rather than after. But the checks are the standard JWT ones and worth stating:

```rust
// Check the JOSE header's alg (and kid, if pinned) BEFORE trusting the signature.
let alg = header.get("alg").and_then(|v| v.as_str()).unwrap_or("");
if alg != constraints.expected_algorithm {
    return Err(OidcError::UnexpectedAlgorithm { /* … */ });
}
```

Order is the point. Reject an unexpected algorithm *before* you verify, so an algorithm-confusion attacker can't nudge you into a scheme you didn't choose. Then the signature, then `iss` must match, `aud` must contain your value, and `iat` must be neither in the future (beyond a few minutes of skew) nor older than the token's lifetime (a replayed stale token). We only ever sign EdDSA, so the expected algorithm is a constant, not a negotiation.

### A signer, not a fresh key per build

The build signer used to mint a brand-new CSR for every single build. New key, new certificate, every artefact. That's wasteful, and worse, there's no stable "this is who signs our images" identity to build a policy around. Now the agent provisions one code-signing identity per namespace, caches it, and reuses it:

```rust
let mut guard = cache.lock().await;
if let Some(existing) = guard.get(namespace) {
    return Ok(existing.clone()); // reuse — not a fresh CSR
}
// … first time: CSR for spiffe://…/job/build-signer, with the CodeSigning EKU …
```

The identity is `spiffe://…/job/build-signer`, stable across builds, and its leaf carries the code-signing EKU, exactly what the tightened verifier now demands. The two halves fit: the signer produces what the verifier requires, and a build-sign → deploy-verify round-trip test proves a signature this signer makes passes the very check enforcement runs. The old ephemeral key wasn't just wasteful, it was decorative: it certified nothing stable. A persistent identity is the difference between a signature and a *signer*.

A laptop cluster found the hole in this after 0.1.0. Provisioning the signer asks the council to sign a CSR, and that starts with a linearised read of the CA: only the leader can answer it. Attaching the signature is a Raft write, which a follower can't make either. A build runs on whichever node has Buildah, and on a quickstart that's node 1, the leader when the cluster is born. Restart the agents, let node 2 win the next election, and every build on node 1 came out unsigned, or failed outright under `require_signatures`. Workload certificates had solved the same problem long before with a leader endpoint; the build signer had simply never been run anywhere else. Now a follower's runner sends `POST /v1/build/sign` to the leader with the build's id, namespace and digests. The leader signs only for a build its Raft state says is still running, with its own cached signer, and a request that has already been forwarded once is refused instead of bouncing between two nodes that each think the other leads.

The build-failure gate stayed exactly as it was. When `require_signatures` is on and signing can't produce a policy-trusted signature (no council, no Workload CA, no signer), the build *fails*. It doesn't report success with an unsigned image. A build that can't be trusted isn't a build that's done.

### Whose key is it, anyway?

Fixing the build signer left one embarrassing sibling behind: `relish sign`. Its help text promised `relish sign myapp:v1`. The agent accepted only a `sha256:` digest. And once you'd dug the digest out of `relish images` and handed it over, the agent did exactly what the build runner used to do: generated a fresh keypair, signed, attached, and threw the private key away. The signature verified. Nothing trusted it. `[images.trust_policy] keys` can only list keys you know in advance, and nobody could know a key that existed for one function call. On a cluster with `require_signatures` on, `relish sign` couldn't get a single image past the gate. It was the ephemeral-key bug again, with a CLI in front.

So who should hold the key? We had two honest options.

The cluster could hold it. We already have a trusted signer (the build signer), so `relish sign` could ask the agent to sign with it, and the policy would accept the result without configuration. That's less code. It also means anyone holding an Admin API token can make any image trusted, because the key sits behind the same API the token opens. Steal a token, bless your backdoored image, deploy it.

The operator could hold it. `relish sign` signs on your machine with your key, and each node trusts that key because its public half is in the node's config file. Now blessing an image takes the private key *and* the right to write node config. A stolen API token gets you nowhere. That's the separation `trust_policy.keys` was designed for, and the verifier already knew how to check it. Only the signing side was missing. We went with the operator.

The flow is three steps, and the private key never crosses the network:

```bash
$ relish sign keygen --out ci-signing.pem
wrote image signing key to ci-signing.pem
public key: BCAURFV8gG6r1LDO...

$ relish sign myapp:v1 --key ci-signing.pem
signed sha256:3f1a… with key sha256:9c2e41d07b5a3f18
```

`relish sign` resolves `myapp:v1` to its manifest digest through `GET /v1/images`, using the same registry-host stripping the deploy-time check uses, signs the *digest* (a tag can move, a digest can't), and posts a `SignatureSubmission`: digest, public key, signature. The agent checks that the signature verifies under the key it came with, attaches it through Raft, and refuses outright if the catalogue doesn't hold that digest. It deliberately doesn't refuse a key its own policy doesn't list (you might sign before rolling the key out to every node). It warns instead, because a deploy on that node would still say no.

We kept ECDSA P-256 rather than the Ed25519 the release signer (Chapter 14) uses. The verifier and the `keys` format already spoke P-256, and one algorithm per trust root is plenty. P-256 keys are also what `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256` makes, so a team with its own key tooling can skip `keygen` entirely.

The key type is a plain struct that owns the PKCS#8 bytes and the parsed `ring` key pair:

```rust
pub struct SigningKey {
    pkcs8: Vec<u8>,
    key_pair: EcdsaKeyPair,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("public_key", &self.public_key_base64())
            .finish_non_exhaustive()
    }
}
```

Almost every struct in this book gets `#[derive(Debug)]`, which prints every field. That's exactly wrong for a private key: one `{:?}` in an error message or a panic and the key is in your logs. So we write the `Debug` implementation by hand. `impl Trait for Type` is how Rust attaches a trait's methods to a type (Go gets there implicitly by method set; Rust makes you say it). Our version prints only the public key, and `finish_non_exhaustive()` renders a trailing `..` so the output admits fields are missing. A test asserts the private bytes never show up.

Writing the key file needed one platform-specific line:

```rust
let mut options = fs::OpenOptions::new();
options.write(true).create_new(true);
#[cfg(unix)]
{
    use std::os::unix::fs::OpenOptionsExt as _;
    options.mode(0o600);
}
```

`create_new(true)` is `O_EXCL`: the open fails if the file exists, so `keygen` can't clobber a key you already trust. `#[cfg(unix)]` compiles the block only on Unix targets, the way `#ifdef` would in C, except the compiler still parses and type-checks everything around it. `OpenOptionsExt` is an *extension trait*: the standard library adds Unix-only methods such as `mode` to the portable `OpenOptions` type, and they only become callable once you import the trait. `as _` imports it without binding a name, since we want its methods, not the name.

The CLI shape needed a small clap trick. We wanted both `relish sign IMAGE --key PATH` and `relish sign keygen --out PATH`, a positional argument and a subcommand on the same command. `#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]` tells clap to try the subcommand first and, when it matches, to stop demanding `IMAGE` and `--key`.

The test that matters is the one the old code could never have passed. `relish_signed_image_is_admitted_only_under_a_policy_trusting_its_key` stands up a single-node council, pushes three manifests, and does what `relish sign` does: resolve through the image listing, sign locally, submit. Then it turns on `require_signatures` with the operator's key and asks the real deploy gate about each image. The operator-signed one comes back pinned to its signed digest. The never-signed one is refused. The one signed by a different key is refused as "not in trust policy". A companion test re-pushes `myapp:v1` with new bytes after signing and checks the new content is refused, because the signature covered the old digest, not the tag. And an `openssl`-generated test key pins the documented `openssl pkey … | tail -c 65 | base64` pipeline to the exact string `keys` expects, so the manual can't drift from the code.

### A tag is a promise nobody keeps

Signatures cover Pickle's images. What about `nginx:1.27`?

Until 0.1.6 the answer was "whatever Docker Hub says today". The spec in Raft kept the tag. A restart pulled it again, the pull-through cache re-checked it every hour, and a replica on a new node resolved it fresh. So one app could run two digests on two nodes, or change its bytes on a restart nobody asked for. Nothing recorded which digest had run, so you couldn't even tell afterwards.

The fix is to resolve the tag once, when you apply, and store both halves: `nginx:1.27@sha256:3f2a…`. OCI references allow a tag and a digest together, and the digest wins. The parser already read that form (it shipped in 0.1.4, along with `pickle::binding::bind_image`, which resolves one tag from the catalogue, upstream or the cache). What was missing was anyone calling it.

We call it in three places, all on the node that writes the spec:

- `POST /v1/apply` on the leader, inside the SSE stream, before the Raft writes. A follower forwards the request and binds nothing itself.
- The GitOps runner, as it turns each changed app into a `RaftRequest::AppSpec`.
- A standalone node's apply and rollback, before the command reaches its agent.

The binder is a small struct holding two registry clients as trait objects:

```rust
#[derive(Clone)]
pub struct ImageBinder {
    remote: Arc<dyn UpstreamRegistry>,
    loopback: Arc<dyn UpstreamRegistry>,
}
```

`dyn UpstreamRegistry` is a *trait object*: a pointer to some value that implements the trait, plus a table of its methods, picked at run time. It's Go's interface value, more or less, except Rust makes you say `dyn` so you know you're paying for the indirection. Production fills both slots with `OciUpstream` (HTTPS, and plain HTTP for `localhost:5000`-style registries, the way the runtime pulls them); tests fill them with a fixed answer. `Arc` (an atomically reference-counted pointer) lets every clone of the binder share the same clients.

Bun hands the binder to the routes as an axum `Extension` layer, and only when its runtime actually pulls images. ProcessGrill pulls no images: since 0.2.1 it refuses an image app outright (#914), so there's nothing to bind on a Mac dev cluster, and asking Docker Hub would only fail the apply. The handler takes `Option<Extension<ImageBinder>>`, so "no layer" arrives as `None` and the image is stored as written. That was the maintainer's call for this question: bind only when the leader's own runtime pulls, and document that a cluster runs one runtime kind.

What if the registry is down? The apply fails with the registry's error, unless the pull-through cache holds the tag, in which case it binds the cached copy and says so. Here we found a hole of our own making. Once every apply binds, every pull asks for `nginx:1.27@sha256:…`, and the cache filed what it fetched under the digest. Nobody ever pulled the bare tag again, so the cache never held "the tag" and the fallback could never fire. `ImageReference` now keeps the tag a bound reference carries (`bound_tag`), and a fresh fill records the image under it too. The suite test `a_bound_pull_through_remembers_the_tag_for_binding_offline` pulls a bound image through the cache, then binds the bare tag with no registry at all.

The Wyse lab found a second hole, in the error rather than the binding (#2145). An app named `burger:v1`, the tag `relish build` would have pushed to Pickle, except nobody had run the build. Pickle didn't hold it, so the binder asked Docker Hub, which answers 401 for a repository it doesn't have, and the apply said `upstream HEAD docker.io/library/burger:v1 failed: Not authorized …; pin it as burger:v1@sha256:… or try again when the registry answers`. Every word was true, and none of it helped. `OciUpstream` now tells a registry that has no such image (401, 403 or 404, or an OCI error code like `MANIFEST_UNKNOWN`) apart from one that's in trouble, and returns `PickleError::UpstreamImageMissing` for the first. `bind_image` turns that into `BindError::NotInPickle` when the name leaves out its registry, so it could have meant Pickle, and `BindError::NoSuchImage` when it names one. Both answer `404` on a standalone node instead of `502`. The tests `a_bare_name_neither_pickle_nor_upstream_has_points_at_relish_build` and `a_registry_that_refuses_or_lacks_the_image_says_it_is_missing` (which serves real 401 and 404 answers on loopback) pin both halves.

That left a cluster still saying `status 500` (#2157). A cluster apply binds inside its event stream, so a slow registry shows up as a wait rather than a follower's forward timing out, and by the time the binder gives up the stream has already answered `200`. HTTP has no way to take a status back. So the stream's last event has to carry it: `ApplyEvent::Error` gained a `status` field, and the leader fills it from `bind_error_status`, the same `match` over `BindError` the standalone route turns into its response. One function, two paths, one answer.

```rust
Error {
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
},
```

The two serde attributes do opposite halves of one job. `skip_serializing_if` leaves the field out of the JSON when it's `None`, so every other error looks the way it always did. `default` lets the field be missing when we read one, so `relish` can still parse an error from a server that never heard of it; it says `500` then, as it did before. That's no promise of compatibility (a new field on the wire bumps the protocol, and nodes on 60 refuse a node on 61), but `relish` is the one program that talks to clusters of every version, and it should at least read their errors. `a_cluster_apply_of_an_image_nobody_built_reaches_relish_as_a_404_naming_pickle` runs the real cluster route on loopback and points `relish`'s own client at it, and `a_streamed_error_with_no_status_still_reports_500` feeds the client an event from an older server.

GitOps needed one more thought. Git says `nginx:1.27`; Raft now says `nginx:1.27@sha256:…`. The diff compared them, saw drift, re-applied, re-bound, and did it again on the next poll, forever. `as_git_wrote_it` reads a bound image back as the tag Git names before comparing, so binding alone isn't drift. A tag that moves upstream gets picked up when the app changes in Git, the same way a manual apply picks it up when you run it.

`relish apply` prints each binding (`web: nginx:1.27 → sha256:3f2a1b9c04d7... (from the registry)`), and because the spec carries the digest, deploy history, `relish inspect` and each instance's status all show it without any change of their own. Rollback came for free too: the spec it restores already names a digest, the binder leaves digests alone, and the rollback runs the bytes that ran before. `a_rollback_restores_the_bound_digest_without_asking_the_registry` proves it with the registry down.

One compile error is worth a paragraph, because you'll meet it. `bind_config` first built a lazy iterator over the config's image slots (`&mut Option<String>`, from apps, their init containers and jobs) and passed it to an `async fn`. Fine on its own. Inside `tokio::spawn`, which needs the whole future to be `Send` for every lifetime, rustc gave up with "implementation of `FnOnce` is not general enough". The iterator's closures carried borrowed lifetimes across an `.await`, and the compiler couldn't prove the result `Send` for all of them. Collecting the slots into a `Vec<(String, &mut Option<String>)>` before the first `.await` fixed it: a `Vec` of references is a plain type with one lifetime, and its `Send`-ness is obvious. When an async function fights you about `Send`, look for a lazy iterator or a guard that lives across an `.await`, and make it concrete before the wait.

Formats moved with it. A node without this code would store and pass around bound references it doesn't expect, so the protocol and state generations went up (`src/compatibility.rs`) and a 0.1.5 cluster refuses this release.

### Saying which registries you trust

Binding fixes *which* bytes run. It says nothing about *whose*. Should a cluster that runs `docker.io/library/*` also run `ghcr.io/someone-you-never-heard-of/miner`? Until now, yes, always. So `node.toml` grew rules for upstream images:

```toml
[[images.trust_policy.upstream]]
match = "docker.io/library/*"

[images.trust_policy.upstream_default]
allow = false
```

They live in node config for the same reason the signing keys do ("Whose key is it, anyway?"): if an API token could edit the list, a stolen token could add its own registry to it.

Two details of the config types are new Rust. `match` is a keyword, so the field can't be called that; serde's `#[serde(rename = "match")]` keeps the TOML key while the struct says `pattern`. And `upstream_default.allow` must default to `true` (today's behaviour), but `#[derive(Default)]` would give `bool`'s default, `false`. So `UpstreamDefault` writes its own:

```rust
impl Default for UpstreamDefault {
    fn default() -> Self {
        Self { allow: true }
    }
}
```

With `#[serde(default)]` on the struct, a `node.toml` that never mentions the section gets that impl, and so does the parent's derived `Default`. A derive would have quietly flipped every existing cluster to an empty allow-list. (A test, `parse_trust_policy_defaults`, now says `allow` is `true` out loud.)

"The most specific rule wins" is one iterator chain in `pickle::trust::matching_rule`:

```rust
policy
    .upstream
    .iter()
    .filter_map(|rule| {
        let specificity = match rule.pattern.strip_suffix('*') {
            Some(prefix) => repository.starts_with(prefix).then_some((0, prefix.len())),
            None => (rule.pattern == repository).then_some((1, rule.pattern.len())),
        }?;
        Some((specificity, rule))
    })
    .max_by_key(|(specificity, _)| *specificity)
    .map(|(_, rule)| rule)
```

Tuples compare field by field, left to right, so `(1, _)` (an exact name) beats any `(0, _)` (a prefix), and between two prefixes the longer one wins. `bool::then_some` turns a condition into an `Option`, and the `?` inside the closure skips a rule that doesn't match. In Go you'd write the loop and keep a running best; here `max_by_key` is that loop.

The check runs twice, like the signature check. At apply, `ImageBinder` judges every image before asking any registry about any of them, so a refused apply names the image and costs no network round trip. Then Bun judges again before every deploy (`enforce_upstream_rules`), because a spec can reach a node without passing this apply: one committed before the rules changed, or a node whose `node.toml` is stricter than the leader's. Both checks skip Pickle's own images, which answer to `require_signatures`, and both skip ProcessGrill, where an image is a placeholder.

The refusal is a `thiserror` struct, `UpstreamRefused`, and the binder's error enum wraps it with `#[error(transparent)] NotAllowed(#[from] UpstreamRefused)`. `transparent` reuses the inner message unchanged; `#[from]` writes the `From` impl, so `check_upstream(...)?` inside `bind_slots` converts the error without a `map_err`. The apply route maps it to a 403, beside the 400 for a bad reference and the 502 for an unreachable registry.

For a while a rule that said `require_signatures = true` stopped the node at startup, because nothing could check it yet. A node that accepted the setting would have skipped the check it promised, which is the worst kind of security setting: one that's on and does nothing. The next section is the check.

### A check that waits for the network

With the cosign verifier and the rules both in place, wiring them together looked like one `if`. A rule matches, it says `require_signatures`, so fetch the `.sig` image and verify it. The catch is *where* that `if` runs.

Bun's trust checks run on the agent loop: a deploy worker sends a `DeployOp::EnforceImageSignature` and the loop answers. Everything the loop did there so far was local (the council's catalogue, the root CA). Fetching a signature isn't. It's a registry round trip, or two, and a slow registry would stall every other command the agent serves while it waited. So the check is split in two. The loop decides, locally, whether an image owes a signature at all (`cosign_check`, which returns a `CosignCheck` value: the image, the rule's keys and where to read signatures from). Then `answer_after_cosign` spawns a task that runs the check with a 60-second deadline and answers the deploy worker, who was waiting on its `oneshot` reply anyway. The loop moves on. The deploy worker can't tell the difference, which is the point.

Where signatures come from is a `SignatureSource`: the pull-through cache when there is one, or the registry directly. Bun builds the agent long before Pickle's cache exists, so the source holds the cache in an `Arc<OnceLock<…>>`. `OnceLock` is a cell you can fill exactly once, from any thread, and read without a lock afterwards; Bun fills it when it builds the cache, and every clone of the source sees it. (`std::sync::OnceLock` is standard library; before Rust 1.70 you'd have reached for the `once_cell` crate.)

A signature covers a digest, never a tag. U1 is what makes this usable: the apply binds `ghcr.io/acme/web:1.2` to `ghcr.io/acme/web:1.2@sha256:5a90…`, and the deploy verifies that cosign's payload names exactly `sha256:5a90…`. An image that reaches a deploy without a digest is refused with "isn't bound to one; apply it again", rather than checked against whatever the tag says today.

The config check changed too. `require_signatures` without `cosign_keys` would refuse everything, and `cosign_keys` without `require_signatures` would look like protection while checking nothing, so both stop the node at startup, as does a key that doesn't parse.

The tests drive real deploys through the agent loop with the cosign fixture behind a stand-in registry: the signed fixture digest deploys; a digest with no `.sig`, the right signature under the wrong key, and an unbound tag are each refused, by name; and an image no signature rule matches deploys as before.

## What we deferred

**TPM sealing** binds the master secret to specific hardware via the TPM chip's Platform Configuration Registers. If someone steals a disk, the master key is useless on different hardware. This is important for production hardening, but requires a TPM 2.0 device and the `tss-esapi` crate (Linux only). We've deferred it to v2.

## What we built

Phase 10 adds a complete security layer on top of the Phase 4 PKI foundation:

- Every workload instance gets a SPIFFE X.509 certificate and OIDC JWT automatically, with exact validity windows and server-rebuilt SANs
- Identity lives in a per-instance directory (tmpfs-backed on Linux root), created before start, removed with the instance, and restored — schedule and all — across agent restarts
- Images are signed (keyless by the build signer, or with an operator key via `relish sign`) and verified before they deploy
- Every apply binds image tags to digests, so every node and restart runs the bytes the apply resolved
- Node-config rules decide which upstream registries a node will run images from, checked at apply and before every deploy
- SecurityState (CAs, tokens, keypairs, CRL, secret seals) is replicated through Raft
- The agent provisions identity during deploy and rotates certificates every 30 minutes
- API tokens are managed via `relish token create/list/rotate/revoke`; Deployer and ReadOnly tokens live 90 days by default, and a rotation keeps the old secret working for a grace period
- Secret keys rotate with a dual-key transition window, one rotation at a time, and finalise verifies every stored secret is re-sealed before the old key is retired
- The CRL tracks revoked certificates
- Egress DNS re-resolves asynchronously

The next chapter tackles advanced observability.

### A path isn't a complete authorisation rule

`GET /v1/status` and `POST /v1/status` are different operations. Our matrix
already recorded both the method and path, but its coverage test compared only
paths. Adding a mutation to an existing read route could therefore leave the
matrix unchanged and the test green.

The coverage test now parses the router source with `syn`, Rust's syntax parser,
and visits route calls. It extracts the first method and any chained methods,
then compares each pair with the matrix. Parsing syntax avoids treating comments
or quoted examples as mounted routes. An unrecognised method-router expression
fails the test, so a future router abstraction must extend the audit deliberately.
`syn` is a development dependency; it doesn't ship in Bun.

This remains an audit guard, not the authorisation mechanism. The existing
request tests still prove that read-only users cannot mutate resources and
scoped users cannot access another tenant. The new regression places a GET and
a POST on one path and verifies that both are collected independently.


### Build signatures need an artefact lifetime

The build signer used to receive the same one-hour certificate as a running
workload, then retain it in a namespace cache indefinitely. A later build failed
its local signature check. An image that had already passed could also stop
deploying after an hour: the deployment gate verifies the certificate chain at
the current time.

Code signing now gets a separate leaf lifetime of at most five years, capped by
the Workload CA's expiry. Its validity starts no earlier than the CA's. The
one-hour mTLS policy stays in place for running workloads. Each build checks the
cached signing chain and renews the signer before its leaf expires, with a day's
lead time or half the issued leaf's lifetime when the CA is nearly expired.
The cache owns both the key and its certificate, so renewal replaces them together.

The gate checks the leaf, every intermediate and the trusted root at the current
time, and refuses expired or revoked authority. These signatures still have a
finite lifetime. Renewing a build signer does not
extend an existing image's certificate. Operators must re-sign retained images
before their chain expires, and after revoking an authority they used. The stored
signature's timestamp supplies no cryptographic proof of when it was made, so it
cannot override expiry or revocation. Images signed under the old one-hour policy
need re-signing too.

The regressions verify an actual cluster signature two hours after issuance,
shorten an issuer's lifetime to check the leaf's upper bound, and place an expired
certificate in the live build cache before asking for the next signer. The
existing expired-chain and revocation tests continue to refuse expired authority.
