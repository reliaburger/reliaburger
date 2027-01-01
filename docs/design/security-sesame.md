# Sesame -- Security, PKI & Identity

**Status:** Partly shipped. The CA hierarchy, node mTLS, join tokens, workload identity and API tokens ship; the sections under Sketches are planned.
**Reconciled against:** not reconciled
**Sketches:** TPM attestation in §5.2, the target key split in §3.2, §4.8, §5.6, root rotation in §5.8, §5.12, §6.6

## 1. Overview

Sesame is Reliaburger's built-in PKI, identity, and security layer. It provides the cryptographic foundation that every other subsystem depends on: mutual TLS between cluster nodes, workload identity certificates for every app and job, API authentication for human operators and CI systems, secret encryption at rest, and network-level firewalling. Raft log entries are encrypted at rest under a key derived from the cluster master key; the Raft snapshot is not (§5.6).

Sesame is not a separate binary or sidecar. It is compiled into the single `reliaburger` binary and activated during `relish init`. Every security primitive -- certificate authorities, certificate signing, token management, secret encryption, firewall rule generation -- is handled by code paths within the existing node roles (council and worker).

**Core responsibilities:**

- **CA hierarchy.** A root CA and three intermediate CAs (Node, Workload, Ingress), each scoped to a single purpose.
- **Node authentication.** Join tokens and mTLS certificate issuance (shipped). TPM attestation is **planned — not yet implemented**: the `AttestationMode::Tpm` variant exists, but there is no TPM code or TPM crate behind it.
- **Workload identity.** SPIFFE-compatible X.509 certificates and OIDC JWTs for every workload, issued via a CSR model, rotated automatically.
- **API authentication.** Scoped tokens with roles, TTLs, and rate limits. Optional OIDC integration with external identity providers.
- **Secret encryption.** Asymmetric age encryption for secrets checked into git. Namespace-scoped keypairs for multi-tenant isolation.
- **Data at rest encryption (Raft log entries only).** Raft log entries are encrypted with AES-256-GCM under a key derived (HKDF-SHA256, fresh salt per entry) from the cluster master key, which is stored on the node. `snapshot.redb` and the vote and log-position metadata are plaintext, and a cluster without a master key writes a plaintext log. This protects a stolen disk or copied log, not a node whose root is compromised. Snapshot encryption with a TPM- or identity-derived key is deferred to #1775; TPM sealing is not implemented.
- **Network security.** nftables perimeter firewall, eBPF inter-app firewall, egress allowlists, namespace isolation -- all managed automatically by Bun.
- **Certificate revocation.** Every mTLS handshake checks the peer against the CRL and the retired-node list in Raft (§5.7). Retiring a node by name with `relish decommission-node` ships; revoking a single certificate by serial, `relish ca revoke`, is planned (#362).

**Design principles:**

1. **Zero-configuration security (target).** A fresh cluster should have mTLS between all nodes, workload identity for all apps, namespace isolation, deny-by-default egress, and encrypted Raft logs. The current egress implementation is narrower: a declared `[app.NAME.egress]` allowlist is deny-by-default and fail-closed, but an app with no block still has unrestricted egress. A cluster-wide default policy remains planned.
2. **Separation of privilege (target — see the note below).** The intended model is that worker nodes never hold CA private keys and can only obtain certificates for workloads they are scheduled to run. **The current implementation does not yet enforce this key split:** every clustered node loads the same cluster master key and its bootstrap security state, from which it can locally unwrap the age private key, the intermediate CA private keys, and the OIDC signing key (see §3.2). A genuine council/worker key separation is planned, not shipped.
3. **Data plane survives control plane failures.** Existing node certificates, firewall rules, and secrets continue working during council outages. Workload certificates are the exception: they last an hour and nothing extends them yet, so a council outage longer than that breaks workload mTLS (§7.1). A local grace period is planned.
4. **Short-lived credentials by default.** Workload certificates live 1 hour, rotated every 30 minutes. Deployer and ReadOnly API tokens live 90 days unless created with `--ttl-days` or `--no-expiry`, and `relish token rotate` replaces a secret with a 24-hour overlap (§5.4). Admin tokens are the exception: they get no default expiry, so the cluster can't lock itself out, and `relish wtf` warns about old ones. Short lifetimes reduce the blast radius of credential theft.

---

## 2. Dependencies

| Component | Role in Sesame |
|-----------|---------------|
| **Raft** (council) | Stores all persistent security state: intermediate CA private keys (encrypted), age secret encryption keypairs, API token hashes, CRL entries, OIDC signing keys. All writes to security state go through Raft consensus. |
| **Bun** (worker agent) | Generates workload keypairs, sends CSRs to council, writes signed certificates to workload tmpfs mounts, manages nftables rules, loads eBPF firewall maps, handles secret decryption, rotates node certificates. |
| **Council** (leader/followers) | Holds intermediate CA private keys (in-memory, decrypted from Raft log). Signs CSRs from worker nodes. Validates that CSR subjects match Meat's scheduling state. Distributes CRLs via the reporting tree. |
| **Meat** (scheduler) | Provides the scheduling state that council uses to validate CSRs -- a worker node can only obtain a certificate for a workload that Meat has scheduled onto that node. |
| **Mustard** (gossip) | Propagates the `cluster_nodes` IP set used by nftables perimeter rules. Membership changes trigger Bun to reconcile firewall state. |
| **Onion** (eBPF service discovery) | Hosts the `connect()` interception point where eBPF firewall checks are enforced. The `firewall_map` BPF map is loaded alongside Onion's existing service map. |
| **Wrapper** (ingress) | Reconstructs Ingress CA material on council-enabled ingress nodes and issues per-SNI leaves for `tls = "cluster"` routes (90 days by default). A cached leaf is reissued on the first handshake after its midpoint, measured from the issuing instant. |
| **Lettuce** (GitOps) | Delivers app configurations containing `ENC[AGE:...]` secret values and `firewall`/`egress` blocks to Bun for processing. |

---

## 3. Architecture

### 3.1 CA Hierarchy

```
Root CA (offline: only in the operator's backup, signs only intermediate CAs)
|
+-- Node CA         -- signs node certificates for inter-node mTLS
|                      Lifetime: 5 years. Stored encrypted in Raft.
|
+-- Workload CA     -- signs workload identity certificates (SPIFFE)
|                      Lifetime: 5 years. Stored encrypted in Raft.
|
+-- Ingress CA      -- signs certificates for tls = "cluster" ingress routes
                       Lifetime: 5 years. Stored encrypted in Raft.
```

The root CA private key is used **only** during `relish init` and on the operator's own machine, when `relish ca rotate` signs a new intermediate from the operator's backup (and, once it ships, `relish ca rotate --root`; see §5.8). After signing the three intermediates, the root private key is encrypted with the cluster's age public key, written to a sealed backup file on the admin's machine, and deleted from all cluster nodes. No cluster node holds the root CA private key during normal operation.

All three intermediate CAs chain to the same root, so a single trust anchor (the root CA certificate) is sufficient for any verifier.

### 3.2 Key Distribution Model

> **Implementation note (important).** The split drawn below is the *target*
> model. It is **not** how the cluster currently boots. Today every clustered
> node is started with the cluster master key (`load_master_key`) and the
> bootstrap security state, which together let *any* node unwrap the age private
> key, the intermediate CA private keys and the OIDC signing key locally. So the
> "NO CA private keys / NO age private key / NO OIDC signing key" line in the
> Worker Nodes box is aspirational — a real key split is planned work. The
> diagram is retained to show the intended separation, not the shipped one.

```
+-------------------------------------------------------------------+
|                        Council Nodes                               |
|                                                                    |
|  Raft Log (at-rest AES-256-GCM planned; NOT wired — plaintext today) |
|  +--------------------------------------------------------------+ |
|  | Node CA private key (wrapped with HKDF-derived key)          | |
|  | Workload CA private key (wrapped with HKDF-derived key)      | |
|  | Ingress CA private key (wrapped with HKDF-derived key)       | |
|  | Age private key (wrapped with HKDF-derived key)              | |
|  | API token hashes                                             | |
|  | OIDC Ed25519 signing keypair                                 | |
|  | CRL entries                                                  | |
|  +--------------------------------------------------------------+ |
|                                                                    |
|  In-Memory (decrypted on startup)                                  |
|  +--------------------------------------------------------------+ |
|  | Node CA keypair          -- for signing node CSRs             | |
|  | Workload CA keypair      -- for signing workload CSRs         | |
|  | Ingress CA keypair       -- for signing ingress CSRs          | |
|  | Age keypair              -- for decrypting secrets            | |
|  | OIDC signing keypair     -- for minting JWTs                  | |
|  +--------------------------------------------------------------+ |
+-------------------------------------------------------------------+

+-------------------------------------------------------------------+
|                        Worker Nodes                                |
|                                                                    |
|  On Disk (via Bun)                                                 |
|  +--------------------------------------------------------------+ |
|  | Node certificate + private key   (for inter-node mTLS)       | |
|  | Root CA certificate              (trust anchor)               | |
|  | Node CA certificate              (for verifying peer nodes)   | |
|  | Workload CA certificate chain    (for verifying workloads)    | |
|  +--------------------------------------------------------------+ |
|                                                                    |
|  Per-Workload tmpfs (ephemeral, destroyed on stop)                 |
|  +--------------------------------------------------------------+ |
|  | Workload certificate + private key                            | |
|  | CA trust chain (Workload CA + Root CA)                        | |
|  | OIDC JWT token                                                | |
|  +--------------------------------------------------------------+ |
|                                                                    |
|  TARGET: NO CA private keys, age key, or OIDC signing key.        |
|  CURRENT: holds the cluster master key + bootstrap state, so it    |
|  can locally unwrap all of the above (key split not yet enforced). |
+-------------------------------------------------------------------+
```

### 3.3 CSR Flow (Workload Certificate Issuance)

```
Worker Node (Bun)                     Council Node (nearest parent)
     |                                          |
     |  1. Generate keypair locally              |
     |     (per workload instance)               |
     |                                          |
     |  2. Create CSR:                           |
     |     - Subject: SPIFFE URI                 |
     |     - SAN: spiffe://cluster/ns/NS/app/APP|
     |     - Public key from step 1              |
     |                                          |
     |  3. Send CSR over inter-node mTLS ------->|
     |     (authenticated by node certificate)   |
     |                                          |
     |                              4. Validate: |
     |                   - Node cert is valid    |
     |                   - CSR subject matches   |
     |                     Meat's scheduling    |
     |                     state for this node   |
     |                   - Workload IS scheduled |
     |                     on requesting node    |
     |                                          |
     |                              5. Sign cert |
     |                     with Workload CA key  |
     |                     Lifetime: 1 hour      |
     |                                          |
     |  6. Receive signed cert <----------------|
     |                                          |
     |  7. Write to workload tmpfs:              |
     |     /var/run/reliaburger/identity/        |
     |       cert.pem                            |
     |       key.pem                             |
     |       ca.pem                              |
     |       token (OIDC JWT)                    |
     |       api-token (OIDC JWT, API audience)  |
     |       bundle.pem                          |
     |                                          |
     |  8. Schedule next rotation                |
     |     (30 min = half of cert lifetime)      |
     |                                          |
```

### 3.4 Node Join Flow

```
Admin                  New Node                  Cluster (any existing node)
  |                       |                              |
  | relish init           |                              |
  | (first node only)     |                              |
  |  -> Generate Root CA  |                              |
  |  -> Generate Node CA, Workload CA, Ingress CA        |
  |  -> Generate age keypair                             |
  |  -> Generate OIDC Ed25519 keypair                    |
  |  -> Generate node cert for self                      |
  |  -> Output join token to stderr                      |
  |                       |                              |
  | relish join --token T |                              |
  | (subsequent nodes)    |                              |
  |                       |  1. Present join token ------>|
  |                       |     (over TLS, server-auth)   |
  |                       |                              |
  |                       |           2. Validate token: |
  |                       |              - Not expired   |
  |                       |              - Not yet used  |
  |                       |              - (optional)    |
  |                       |                TPM attest.   |
  |                       |                              |
  |                       |  3. Receive node cert <------|
  |                       |     signed by Node CA        |
  |                       |                              |
  |                       |  4. All future communication |
  |                       |     uses mTLS with node cert |
  |                       |                              |
```

A node certificate names the node id as a SPIFFE URI SAN and a DNS SAN, and,
from 0.2.6, the address the issuer saw the join or renewal request come from
as an IP SAN, so a strict client can connect by address
([#1508](https://github.com/reliaburger/reliaburger/issues/1508)). Loopback and
unspecified addresses are left out, and nothing in the CSR is used. A node
whose certificate doesn't name its advertised address renews once to get it,
which covers the first node and a node that moved; Bun reaches its own API at
that address, so the leader's own renewal arrives from it too.

A node with no Raft seat replicates no security state, so it fetches the
leader's `SecurityState::node_view()` from `/v1/cluster/security-view` over
mTLS on every security refresh (#1477). The leader reads its state
linearizably and checks the caller's node certificate as renewal does. The
view keeps the CA certificates, API token hashes, the CRL, node leaf records,
the wrapped age keys and the wrapped Ingress CA key. It drops the root, Node
and Workload CA keys, the OIDC signing key, join tokens, secret seals,
pending intermediates and the serial counter. Beside the security state, the
view carries every `[permission]` block from the desired state (#2538). The
blocks narrow the tokens the view hands over, so without them a seatless node
treated a narrowed token as unrestricted on both the API and the registry.
It also carries the ACME state less the account: settings, pending HTTP-01
challenges and certificates with their sealed keys, so a seatless ingress
node answers the leader's challenges and serves its certificates (#2751).
`CouncilNode::permissions` and `CouncilNode::permission` answer from the
replica, or from the adopted view on a node whose replica holds no security
state, and both `permission_map` and Pickle's write gate read through them.

Where the leader is comes from gossip, and gossip is authenticated only by
a key every node holds, so a forged leader hint could have pointed seatless
nodes at a compromised worker (#2406). The node therefore asks only a node
that is a voter of the council it knows: its own Raft membership, or, while
it has none, the council `relish join` saved beside its identity
(`council.json`, see `docs/design/gossip-mustard.md`, "Council membership
check"). The TLS connection is bound to that voter's node id, and a node that
isn't a voter is refused before the service token leaves the node.

---

## 4. Data Structures

All structs below are Rust sketch-level definitions. Actual implementations will include `serde` derives, validation logic, and builder patterns where appropriate.

### 4.1 Certificate Authority

```rust
/// Represents one CA in the hierarchy (root, node, workload, or ingress).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertificateAuthority {
    /// Which CA this is.
    pub role: CaRole,

    /// DER-encoded X.509 certificate.
    pub certificate_der: Vec<u8>,

    /// DER-encoded private key, encrypted with HKDF-derived wrapping key.
    /// None for the root CA on cluster nodes (root key is deleted after init).
    pub private_key_wrapped: Option<WrappedKey>,

    /// Serial number of this CA certificate.
    pub serial: SerialNumber,

    /// When this CA certificate expires.
    pub not_after: SystemTime,

    /// When this CA certificate was issued.
    pub not_before: SystemTime,

    /// The parent CA's serial (None for the root CA).
    pub issuer_serial: Option<SerialNumber>,

    /// Generation counter: 0 at init, one more per rotation of the role
    /// (`RaftRequest::CaRotationBegin`, §5.8).
    pub generation: u64,

    /// `Active` signs and is trusted; `Retiring { until }` is only trusted,
    /// until the rotation is finalised.
    pub state: CaState,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaRole {
    Root,
    Node,
    Workload,
    Ingress,
}

/// A private key encrypted with an HKDF-derived wrapping key.
/// The wrapping key is derived from the node's certificate private key,
/// optionally sealed to TPM PCRs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WrappedKey {
    /// AES-256-GCM ciphertext of the private key DER.
    pub ciphertext: Vec<u8>,

    /// 96-bit nonce for AES-256-GCM.
    pub nonce: [u8; 12],

    /// HKDF salt (random, stored alongside ciphertext).
    pub hkdf_salt: [u8; 32],

    /// HKDF info string identifying the purpose of this key.
    pub hkdf_info: String,
}
```

### 4.2 Node Certificate

```rust
/// A certificate issued to a cluster node for inter-node mTLS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCertificate {
    /// The node's unique identifier (used as CN in the certificate).
    pub node_id: NodeId,

    /// DER-encoded X.509 certificate, signed by the Node CA.
    pub certificate_der: Vec<u8>,

    /// DER-encoded private key (stored on the node, not in Raft).
    /// Not serialised into Raft state -- kept only on the local node.
    #[serde(skip)]
    pub private_key_der: Vec<u8>,

    /// Serial number assigned by the Node CA.
    pub serial: SerialNumber,

    /// Certificate validity period.
    pub not_before: SystemTime,
    pub not_after: SystemTime,  // default: 1 year from issuance (see §6.1.1)

    /// The Node CA generation that signed this certificate.
    pub ca_generation: u64,
}
```

### 4.3 Workload Identity

```rust
/// The full identity bundle for a running workload instance.
#[derive(Debug)]
pub struct WorkloadIdentity {
    /// The SPIFFE URI for this workload.
    pub spiffe_uri: SpiffeUri,

    /// DER-encoded X.509 certificate, signed by the Workload CA.
    pub certificate_der: Vec<u8>,

    /// DER-encoded private key (generated per-instance, never leaves tmpfs).
    pub private_key_der: Vec<u8>,

    /// PEM-encoded CA trust chain (Workload CA cert + Root CA cert).
    pub ca_chain_pem: String,

    /// OIDC JWT token, signed by the cluster's Ed25519 OIDC signing key.
    pub jwt_token: String,

    /// When this identity was issued.
    pub issued_at: SystemTime,

    /// When the certificate expires (default: 1 hour from issuance).
    pub expires_at: SystemTime,

    /// When the next rotation should occur (default: 30 min from issuance).
    pub next_rotation: SystemTime,

    /// Whether this certificate is operating under a grace period extension.
    pub grace_extended: bool,
}

/// A SPIFFE URI identifying a workload.
/// Format: spiffe://CLUSTER/ns/NAMESPACE/app/APP_NAME
///     or: spiffe://CLUSTER/ns/NAMESPACE/job/JOB_NAME
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SpiffeUri {
    /// The trust domain (cluster name, e.g., "prod").
    pub trust_domain: String,

    /// The namespace containing the workload.
    pub namespace: String,

    /// The workload type (app or job).
    pub workload_type: WorkloadType,

    /// The workload name.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkloadType {
    App,
    Job,
}

impl SpiffeUri {
    /// Renders the full URI string.
    /// Example: "spiffe://prod/ns/default/app/api"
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

The implementation reads the trust domain from `[cluster].name`. `relish init`,
`relish setup` and `relish dev create` persist the requested cluster name into
every generated node config; Bun validates the DNS-style value once at startup
and passes it unchanged into app, job, OIDC and build-signing issuance. The
historical hard-coded `default` domain remains only as the backwards-compatible
config default.

### 4.4 API Token

```rust
/// An API token for human or CI access to the cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiToken {
    /// Human-readable name for the token (e.g., "ci-deploy").
    pub name: String,

    /// SHA-256 digest of the full token secret (`rbrg_` + 64 hex
    /// characters). No salt: see "Why SHA-256, not Argon2id" in §5.4.
    pub token_hash: Vec<u8>,

    /// The role granted to this token.
    pub role: ApiRole,

    /// Optional scope restrictions.
    pub scope: TokenScope,

    /// When the token expires; `None` means never. A Deployer or ReadOnly
    /// token created without `--ttl-days` or `--no-expiry` gets the leader's
    /// `[security.tokens] default_ttl` (90 days); Admin tokens get none (§5.4).
    pub expires_at: Option<SystemTime>,

    /// When the token's current secret was issued (creation, then each
    /// rotation).
    pub created_at: SystemTime,

    /// Last time the token was used. Shipped, but *not* stored here: each
    /// node keeps it in memory (`sesame::auth::TokenLastUsed`, keyed by the
    /// token's principal id) and `GET /v1/token/list` merges every node's
    /// answer, the latest per token (§5.4).
    pub last_used: Option<SystemTime>,

    /// Per-token rate limit (requests per second). Default: 100.
    pub rate_limit_rps: u32,

    /// After `relish token rotate`, the old secret while it is still
    /// accepted (shipped as `previous_secret: Option<PreviousSecret>`, §5.4).
    pub rotation_grace: Option<RotationGrace>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ApiRole {
    Admin,
    Deployer,
    ReadOnly,
}

/// Scope restrictions on an API token.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenScope {
    /// If set, token can only act on these app names.
    pub apps: Option<Vec<String>>,

    /// If set, token can only act within these namespaces.
    pub namespaces: Option<Vec<String>>,

    /// If set, token can only perform these actions.
    pub actions: Option<Vec<String>>,
}

/// Grace period state during token rotation (shipped as
/// `sesame::types::PreviousSecret { token_hash, token_salt, valid_until }`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RotationGrace {
    /// Hash of the old token that is still accepted.
    pub old_token_hash: Vec<u8>,
    pub old_token_salt: Vec<u8>,

    /// When the old token stops being accepted. Default: 24h after rotation.
    pub grace_expires_at: SystemTime,
}
```

### 4.5 Age Keypair (Secret Encryption)

```rust
/// An age keypair used for encrypting/decrypting secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgeKeypair {
    /// The scope of this keypair.
    pub scope: AgeKeyScope,

    /// The age public key (safe to distribute).
    /// e.g., "age1qy8m5kz..."
    pub public_key: String,

    /// The age private key, wrapped with HKDF-derived key.
    pub private_key_wrapped: WrappedKey,

    /// Generation counter, incremented on `relish secret rotate`.
    pub generation: u64,

    /// Whether this key is read-only (old generation, kept for decryption
    /// of not-yet-re-encrypted secrets during rotation).
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgeKeyScope {
    /// The cluster's own keypair. It opens no workload's values (§5.5).
    ClusterWide,

    /// A namespace's keypair, the only kind that opens its values (§5.5).
    Namespace(String),
}
```

### 4.6 Certificate Revocation List

> **As built.** The CRL lives in `SecurityState` in Raft, beside the retired
> node ids that `relish decommission-node` records, and every node refreshes
> its copy from Raft every five seconds (§5.7). The listing is the original
> design. No command adds a serial to it yet (#362, planned).

```rust
/// The cluster's certificate revocation list, replicated through Raft.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Crl {
    /// The list of revoked certificate serial numbers.
    pub entries: Vec<CrlEntry>,

    /// Monotonically increasing version, incremented on every CRL update.
    pub version: u64,

    /// When this CRL was last updated.
    pub updated_at: SystemTime,

    /// Signature over the CRL by the issuing CA (for integrity verification).
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrlEntry {
    /// Serial number of the revoked certificate.
    pub serial: SerialNumber,

    /// Which CA issued the revoked certificate.
    pub issuer: CaRole,

    /// When the certificate was revoked.
    pub revoked_at: SystemTime,

    /// Human-readable reason (e.g., "node-07 compromised").
    pub reason: String,
}
```

### 4.7 Firewall Rules

> **As built (#677).** The listing below is the original design: none of its
> types (`FirewallRule`, `AppRef`, `EgressRule`, `ResolvedEgressEntry`,
> `NftablesState`, `BpfFirewallEntry`) exists in `src/`. The binary
> keys `firewall_map` by `(source cgroup, destination app id)` and grants only
> cross-namespace paths (D4): apps in one namespace always reach each other,
> and `allow_from` names `app` or `namespace/app` sources from other
> namespaces. Apps and jobs both take `[firewall] allow_from`; a job's
> destination identity is `0x8000_0000 | hash(namespace/name)`, a service's
> its VIP. A job can also be the source `allow_from` names (#737): each task
> cgroup is bound in `cgroup_source_map` to its run identity
> (`hash(namespace/job)`), and the grant keys `firewall_map` on
> `1 << 63 | identity` instead of a cgroup, so it holds before the job's
> first task starts. Isolation covers real destinations as well as VIPs through
> `destination_map` (see the Onion design, §4), and the
> `reliaburger_isolation` nftables table repeats the check on the forward
> path between local containers, for traffic that never meets a socket hook.
> A node that can't enforce isolation refuses `allow_from` at deploy and in
> task-array admission. Config validation checks every `allow_from` source and
> egress entry for apps and jobs alike.

```rust
/// A per-app eBPF firewall rule controlling inbound connections.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirewallRule {
    /// The destination app that this rule protects.
    pub target_app: String,

    /// The target app's namespace.
    pub target_namespace: String,

    /// List of source apps allowed to connect.
    /// If empty, all apps in the same namespace are allowed (default).
    pub allow_from: Vec<AppRef>,
}

/// A reference to an app (possibly in another namespace).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRef {
    /// App name, e.g., "api".
    pub name: String,

    /// Namespace. Defaults to the target app's namespace.
    pub namespace: Option<String>,
}

/// An egress allowlist rule controlling outbound connections from an app.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EgressRule {
    /// The app this rule applies to.
    pub app_name: String,

    /// The app's namespace.
    pub namespace: String,

    /// Allowed outbound destinations.
    pub allow: Vec<EgressDestination>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EgressDestination {
    /// A hostname:port pattern (may include wildcards).
    /// e.g., "*.amazonaws.com:443", "api.stripe.com:443"
    HostPort {
        pattern: String,
        port: u16,
    },

    /// A CIDR:port range.
    /// e.g., "10.0.0.0/8:5432"
    CidrPort {
        cidr: IpNet,
        port: u16,
    },
}

/// Resolved egress destination for nftables set insertion.
#[derive(Debug, Clone)]
pub struct ResolvedEgressEntry {
    pub ip: IpAddr,
    pub port: u16,

    /// TTL from DNS resolution; entry is refreshed before expiry.
    pub dns_ttl: Duration,

    /// The original hostname this was resolved from (for audit logging).
    pub source_hostname: Option<String>,
}

/// The nftables state managed by Bun on each node.
#[derive(Debug, Clone)]
pub struct NftablesState {
    /// IP addresses of all cluster nodes (from Mustard gossip).
    pub cluster_nodes: HashSet<IpAddr>,

    /// Operator CIDR ranges allowed to reach the API port (only that port).
    pub operator_cidrs: Vec<IpNet>,

    /// Host ports published to workloads: the `published` set, which only
    /// cluster members reach. Follows the port allocator (#2537).
    pub published_ports: BTreeSet<u16>,

    /// Per-app egress sets (app name -> resolved destinations).
    pub egress_sets: HashMap<String, Vec<ResolvedEgressEntry>>,

    /// Version counter for reconciliation (incremented on every change).
    pub version: u64,
}

/// Entry in the eBPF firewall_map, keyed by destination cgroup ID.
#[derive(Debug, Clone)]
pub struct BpfFirewallEntry {
    /// Cgroup ID of the destination app.
    pub dest_cgroup_id: u64,

    /// Set of source cgroup IDs allowed to connect.
    pub allowed_sources: HashSet<u64>,
}
```

### 4.8 OIDC Structures

```rust
/// The OIDC signing configuration for workload identity JWTs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcSigningConfig {
    /// Ed25519 private key for signing JWTs, wrapped.
    pub signing_key_wrapped: WrappedKey,

    /// Ed25519 public key (published via JWKS endpoint).
    pub public_key_der: Vec<u8>,

    /// Key ID for the JWKS entry.
    pub key_id: String,

    /// The issuer URL (e.g., "https://reliaburger.prod.example.com").
    pub issuer: String,
}

/// A replaced signing key that still verifies until `not_after` (#709).
/// `SecurityState::retiring_oidc_keys` holds them; the private key is gone.
pub struct RetiringOidcKey {
    pub public_key_der: Vec<u8>,
    pub key_id: String,
    pub not_after: u64, // Unix seconds
}

/// Claims embedded in a workload identity JWT.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadJwtClaims {
    /// Issuer: the cluster's OIDC endpoint URL.
    pub iss: String,

    /// Subject: the workload's SPIFFE URI.
    pub sub: String,

    /// Audience. `token` carries exactly `["spiffe://CLUSTER"]`, and
    /// `api-token` exactly `["reliaburger-api:CLUSTER"]` (§5.3); per-app
    /// audiences are planned but not yet appended (§6.6).
    pub aud: Vec<String>,

    /// Expiration time (Unix timestamp).
    pub exp: u64,

    /// Issued-at time (Unix timestamp).
    pub iat: u64,

    /// Custom claims.
    #[serde(rename = "reliaburger.dev/namespace")]
    pub namespace: String,

    #[serde(rename = "reliaburger.dev/app")]
    pub app: String,

    #[serde(rename = "reliaburger.dev/cluster")]
    pub cluster: String,

    /// The issuing node's id. NOTE: currently populated with the literal
    /// string "local", not the real node id (planned fix).
    #[serde(rename = "reliaburger.dev/node")]
    pub node: String,

    #[serde(rename = "reliaburger.dev/instance")]
    pub instance: String,
}
```

### 4.9 Join Token

```rust
/// A one-time-use join token for adding a node to the cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinToken {
    /// Cryptographically random token value (never stored in plaintext;
    /// only the hash is persisted in Raft).
    pub token_hash: [u8; 32],

    /// When the token expires. Default: 15 minutes from creation.
    pub expires_at: SystemTime,

    /// Whether the token has been consumed.
    pub consumed: bool,

    /// Node attestation mode required for this token.
    pub attestation_mode: AttestationMode,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AttestationMode {
    /// No additional attestation beyond the join token.
    None,

    /// Require TPM 2.0 attestation quote during join.
    Tpm,

    /// Require a pre-issued client certificate from an external CA.
    Certificate,
}
```

A token names one node id. The council refuses to create or consume a token, or
to allocate a node leaf serial, for a node id with the same Raft id
(`raft_id_from_name`, a djb2 hash of the name) as a different node in `SecurityState::node_leaves` or the CRL's retired
nodes, so two nodes never share a seat in the council directory (#2050).

### 4.10 Raft Log Encryption

> **Planned shape.** `RaftLogEncryption`, `tpm_sealed` and `PcrValue` don't
> exist in `src/`; §5.6 describes what ships.

```rust
/// Encryption state for the Raft log on a council node.
#[derive(Debug)]
pub struct RaftLogEncryption {
    /// Intended design. Today each entry's AES-256-GCM key is derived via
    /// HKDF from the cluster master key with a per-entry salt (§5.6).
    pub log_encryption_key: [u8; 32],

    /// HKDF salt (stored alongside the encrypted Raft log on disk).
    pub hkdf_salt: [u8; 32],

    /// Whether the key derivation is sealed to TPM PCRs.
    pub tpm_sealed: bool,

    /// The TPM PCR values the key is bound to (if tpm_sealed is true).
    pub pcr_values: Option<Vec<PcrValue>>,
}

#[derive(Debug, Clone)]
pub struct PcrValue {
    pub index: u32,
    pub digest: Vec<u8>,
}
```

---

## 5. Operations

### 5.1 Cluster Initialisation (`relish init`)

This is the single most security-critical operation. It generates all root key material.

**Sequence:**

1. Generate a 4096-bit RSA root CA keypair (or Ed25519 if `ca_algorithm = "ed25519"` is configured).
2. Self-sign the root CA certificate with a 10-year validity period.
3. Generate three intermediate CA keypairs (Node CA, Workload CA, Ingress CA).
4. Sign all three intermediate CA certificates with the root CA, each with a 5-year validity period.
5. Generate an age keypair for secret encryption.
6. Generate an Ed25519 keypair for OIDC JWT signing.
7. Generate a node certificate for the first node, signed by the Node CA (1-year validity).
8. Derive the HKDF wrapping key from the first node's certificate private key.
9. Wrap all sensitive keys (intermediate CA private keys, age private key, OIDC signing key) with the wrapping key.
10. Write the wrapped keys to the initial Raft log entry.
11. Seal the root CA private key and certificate into the operator's backup
    (`RootBackup`, the `relish ca backup` format) and write it to
    `--root-backup`, before any other file: to a passphrase (prompted twice at
    a terminal, or `--passphrase-file`) or to `--recipient age1...`. Without a
    terminal and without those flags, `relish init` refuses (#709). Open the
    written file again and check it against the root's fingerprint (a
    recipient seal can only be checked as an age file sealed to a recipient);
    if anything fails, write nothing else.
12. The root key is in no other file, in the Raft state or on the node. The
    setups that run on the operator's machine (`relish setup --ssh`,
    `--quickstart`, `relish dev create`, `relish cluster create --bare-metal`)
    seal it instead to a fresh age identity written to
    `~/.reliaburger/root-backup-keys/`, apart from the backup, and print both
    paths. No node, seed or appliance ever receives either.
13. Drop the root CA private key from memory.
14. Write the first node config with `require_mtls = true`; when Bun starts
    with that file, it refuses to enter cluster mode without the identity and
    brings up the authenticated transports.

The master key and security-bootstrap files are both written with mode `0600`.
Bun enforces that at load time, so a generated bootstrap never relies on a
world-readable interval or asks the operator to repair permissions manually.

This is the normal path, and since 0.2.1 it's also the default: `[security]
require_mtls` defaults to `true`, so a node config that omits it, or omits the
whole section, fails closed. `bun --cluster` with no identity on disk refuses to
start with the command that fixes it, `relish init` on a bootstrap node or
`relish join` on a joiner. Single-node `bun` without `--cluster` doesn't read
the setting. `relish dev create` builds an mTLS cluster the way
`relish setup --quickstart` does, from the same bootstrap code: it generates the
CA, master key and first identity on the host, then enrols every other Lima VM
with a join token and `relish join`. The bootstrap's administrator token is
named by the caller: `laptop-admin` for the quickstart, `dev-<cluster>-admin`
for a dev cluster (#930).

Plaintext is an explicit opt-in, and there are only two: `relish init
--development-plaintext`, and test fixtures that write `require_mtls = false`.
The generated file embeds a development-only warning, the command prints it,
and Bun repeats it at every cluster start. Don't reuse such a config elsewhere.
A plaintext cluster has no cluster registry, because the registry needs mTLS
(#792), so it can't pull Docker Hub short names such as `nginx:1.27`. That's
deliberate: Pickle stays the only path to Docker Hub, and no node ever falls
back to a direct pull that skips the cluster's cache and policy (#870).

The transport contract has one deliberate split. Raft and reporting require a
valid, unrevoked node certificate at the TLS handshake. The agent API also
presents a node certificate, and node-to-node clients present theirs, so peer
calls are mutually authenticated. Relish and browsers don't hold node keys,
so the API listener permits an absent client certificate and authorises those
requests with bearer tokens or session cookies. Gossip is UDP and uses the
cluster-master-key-derived HMAC instead of TLS.

A node certificate gets a peer through the Raft handshake, but every node
holds one, workers included, so the Raft listener also checks council
membership on every RPC (`council::admission`). An `AppendEntries` or
`InstallSnapshot` comes from a leader and a `Vote` from a candidate, and both
are voters, so the node the RPC names as its leader or candidate must be a
voter in the receiver's council (the voters of its committed and effective
Raft membership, never gossip) and must be the node named in the
connection's certificate. Anything else is closed without reaching Raft, and
its recovery epoch never moves the receiver's fence; a sender on an older
epoch is still told the newer one. Two cases keep legitimate members in:

- A fresh node with no membership serves whoever replicates to it, because
  that is how a learner joins. It holds no Raft state yet.
- A member whose membership is behind (the leader or a candidate joined
  while it was away) asks the voters it knows, over node-id-bound mTLS,
  whether the sender is a voter in their councils. It asks about replication
  and about a vote whose log is at least as long as its own, since a council
  that lost its leader may need that vote. If one names it, under the same node name, the
  member admits it for 60 seconds while it catches up from the log.

A fresh node's first contact is therefore trusted on first use, and a node
that still counts a former voter as a voter admits that node's RPCs until
its own log catches up. Plaintext clusters have no certificate to bind, so
there the RPC's claimed sender must still be a voter but is not
authenticated.

**Output to admin:**

```
Cluster initialised.

  Cluster name:    prod
  Root CA:         serial 0x01, expires 2036-02-16
  Node CA:         serial 0x02, expires 2031-02-16
  Workload CA:     serial 0x03, expires 2031-02-16
  Ingress CA:      serial 0x04, expires 2031-02-16

  IMPORTANT: The root CA key is only in this backup:
    /media/usb/prod-root-backup.age

  Move it off this node and keep it offline. Losing it means a
  full PKI re-bootstrap the next time a CA needs the root.

  To enrol another node, start this one, then mint a token bound
  to that node's id:
    relish join-token create --node-id <node-id>
```

`init` mints no join token: a token is bound to the one node id it may enrol
(§5.2), and bootstrap cannot know the id of a node you haven't added yet. The
operator mints one after boot with `relish join-token create --node-id`.

### 5.2 Node Join (`relish join`)

After bootstrap, an administrator creates one credential per joining node:

```bash
$ relish --endpoint https://leader.example:9117 \
    --ca-cert root-ca.crt --token "$ADMIN_TOKEN" \
    join-token create --node-id node-02 --ttl 15m
```

`POST /v1/join-token/create` accepts `ttl_seconds` in the bounded range
`1..=3600`, requires the Admin role, generates the secret on the leader and
commits only its SHA-256 hash, expiry and attestation mode through
`RaftRequest::CreateJoinToken`. The response carries the plaintext once. A
follower forwards the request with the caller's own credential (#1506) and
generates nothing itself; the leader repeats every check. If the leader doesn't
answer within 20 seconds the caller gets a `504`, and a token may have
committed: only its hash, which nobody holds the plaintext for, so it can't be
used and it expires by itself. A retired node id gets a `409`.

1. The joining node connects to the current leader over TLS (server-authenticated only at this stage, using the root CA certificate that was provided alongside the join token or downloaded via a trust-on-first-use pinning step).
2. The joining node presents the join token.
3. The leader validates that the token exists, is not expired and has not already been consumed.
4. One Raft entry atomically marks the token consumed and allocates the certificate serial. A retry or concurrent reuse is refused.
5. If `node_attestation = "tpm"`: the joining node presents a TPM attestation quote, which the leader verifies against the pre-registered endorsement keys. **(Planned — not implemented. The `Tpm` attestation mode is a config/enum placeholder with no TPM code behind it; do not rely on it.)**
6. If `node_attestation = "certificate"`: the joining node presents a client certificate. The leader verifies it against the configured external CA trust store.
7. The leader signs the joining node's CSR with the Node CA. The node's private key never crosses the network.
8. The signed certificate, the Node CA certificate and the root CA certificate are sent to the joining node.
9. The joining node transactionally stores the identity. Provisioning still has to supply its config and cluster master key, and start Bun before it participates in gossip.

### 5.3 Workload Certificate Rotation

Bun on each worker node maintains a rotation schedule for every running workload:

1. **Initial issuance.** When Bun starts a workload, it immediately generates a keypair and sends a CSR to its nearest council parent.
2. **Validation.** The council member checks that the requesting node (identified by its mTLS node certificate CN) is scheduled to run the workload (verified against Meat's scheduling state).
3. **Signing.** The council member signs the certificate with the Workload CA, sets a 1-hour lifetime, and returns it.
4. **Writing.** Bun writes `cert.pem`, `key.pem`, `ca.pem`, `bundle.pem`, `token` (OIDC JWT) and `api-token` (the same JWT with the API's audience, §5.3) to the workload's tmpfs mount at `/var/run/reliaburger/identity/`.
5. **Rotation timer.** Bun schedules the next rotation for 30 minutes later (half the certificate lifetime). It renews sooner when the trusted Workload CAs change: an identity whose `ca.pem` isn't the bundle the council's current trust set gives is renewed within about a minute, spread and bounded as step 4 of the Intermediate CA rotation describes (#2758).
6. **Pre-fetch.** At the 30-minute mark, Bun generates a new keypair, sends a new CSR, receives the new certificate, and atomically writes the new files to the tmpfs mount.
7. **Council unreachable.** If the CSR fails, Bun keeps the current certificate and tries again on every rotation tick (every second, one signing per instance in flight). Nothing extends it: when its hour runs out it has expired, peers that verify it refuse it, and Bun logs `identity expired` for the instance (`check_identity_rotation` in `src/bun/agent/identity.rs`). A certificate's signed `notAfter` can't be extended locally anyway, because the peer checks it. Bun keeps asking after expiry too, so a certificate that ran out during a council outage is renewed as soon as a leader signs again, without restarting the instance (#2533).
8. **No identity yet.** A first CSR that fails (the leader is restarting, say) leaves the instance with no identity, and the rotation tick asks again every 30 seconds for any started instance: one still waiting for its first healthy probe, as well as `Running` and `Unhealthy` ones. An app that waits for its certificate before it serves its health check can't pass a probe until then, so when its `startup_timeout` runs out with no identity, Bun restarts it under its restart policy (`restart.identity_missing`, with the probe evidence) instead of marking it `Failed` (#2756). An identity that lands while the instance still waits for its first healthy probe starts its startup window again. With no signer at all, that's one restart per `startup_timeout` (see `agent-bun.md`, Health wait).

> **Grace period: planned, not implemented.** The design keeps the current certificate past expiry for up to 4 more hours (configurable) when the council is unreachable, logs a security event, warns in `relish wtf` and fires an alert. `extend_grace_period` and `RotationState::GracePeriod` in `src/sesame/identity.rs` model it, but nothing in Bun's renewal loop calls them, and a peer would still refuse the certificate. The `cert_grace_period` key in §6.1 is part of the same sketch.

**Host-side layout.** The mount source is a per-*instance* directory, `{volumes}/.identity/{instance_id}` — never shared between replicas of the same app, so no replica can overwrite another's private key. Bun prepares the directory before the container is created (it is the bind-mount source); on Linux, running as root, it is backed by a dedicated size-bounded tmpfs (`mode=0700`) so key material never touches persistent storage, and the key/token files are chowned to the container's runtime UID. On other platforms it is a plain `0700` directory (documented gap). The directory is removed — and the tmpfs unmounted — when the instance stops, is replaced by a rolling deploy, or is rolled back.

**Restart safety.** Alongside the PEM files, Bun writes a `meta.json` sidecar (SPIFFE URI, issuance/expiry/rotation timestamps — no secrets). After a Bun restart or self-upgrade, workload adoption rebuilds each instance's `WorkloadIdentity` and its rotation schedule from this directory, so rotation continues on the original timetable instead of restarting from `identity: None`. Identity directories with no live owner are swept at adoption.

**Certificate contents.** The council rebuilds every certificate field server-side from the expected identity; the only input taken from the CSR is the public key. Extra SANs in a hostile CSR are never signed. Validity is an exact timestamped window (`now − 5 min` skew backdate to `now + 1 h`), not calendar dates.

**OIDC JWT minting** happens at the same time as certificate issuance. The council member constructs the JWT with the workload's SPIFFE URI as the `sub` claim, the cluster's OIDC issuer as `iss`, and a single audience `spiffe://CLUSTER`. The JWT is signed with the Ed25519 OIDC signing key and returned alongside the signed X.509 certificate.

**Token audience.** It mints a second JWT with the same claims and the audience `reliaburger-api:CLUSTER` (`sesame::oidc::api_audience`). Bun writes the first as `token`, the one a workload hands to its peers and to cloud federation, and the second as `api-token`. The API's `WorkloadJwtVerifier` accepts only the second audience (`JwtConstraints::for_api`), so a party that receives `token` can't present it as an API login, and `api-token` isn't valid where `spiffe://CLUSTER` is expected. Both are owner-only files with the same one-hour lifetime and rotation.

> **Two claim details differ from the aspirational model.** (1) The `aud` claim
> is exactly `["spiffe://<cluster>"]` today (`["reliaburger-api:<cluster>"]` on
> `api-token`) — **per-app audiences from
> `[app.NAME.identity]` are not appended** (that is planned, §6.6). (2) The
> `reliaburger.dev/node` claim is currently the **literal string `"local"`**,
> not the issuing node's id — the CSR-signing path passes `"local"` as the node
> identifier. Treat the per-app-audience and real-node-id stories as planned.

### 5.4 API Token Lifecycle

**Creation:**

```bash
$ relish token create --name ci-deploy --role deployer \
    --apps "web,api" --namespaces "production" --ttl-days 30
```

1. Generate a 256-bit cryptographically random token secret
   (`sesame::token::TOKEN_SECRET_BYTES`, asserted at compile time to be at
   least 32 bytes).
2. Hash the whole plaintext, `rbrg_` prefix included, with SHA-256
   (`sesame::token::hash_secret`). The function refuses any secret that
   isn't `rbrg_` plus 64 hex characters, so nothing short or human-chosen
   can end up behind the fast hash.
3. Store the digest, role, scope, and expiry in Raft.
4. Return the plaintext token to the user, with its expiry. It is never stored
   in plaintext.

Only the leader mints. A follower forwards the request with the caller's own
credential (#1496), and the leader repeats every check, so the `[permission]`
check and the default lifetime are always the leader's. Once the write commits,
the node the client spoke to copies the stored record from its own replica into
its token store, so the secret works there on the next request. A follower
finds the record by hashing the secret in the leader's answer and waits up to
two seconds for its replica to apply it. A follower lagging further answers
anyway and gets the token from the five-second refresh, as every other node
does. A leader that doesn't answer a forwarded create within 20 seconds gets
the caller a `504`; the token may have committed with its secret lost.

**Verification.** `sesame::auth::authenticate` turns away a bearer that
doesn't have the token shape with a string check. Otherwise it hashes the
bearer once and compares the digest with every stored secret (each token's
current one, and its previous one during a rotation's grace period) using a
constant-time comparison (`sesame::ca::constant_time_eq`, the one join
tokens use). The whole check takes a few microseconds, so it runs inline on
the request's async task: no semaphore, no blocking thread and no
verified-token cache.

**Why SHA-256, not Argon2id (0.2.1, #912).** Until 0.2.1 the stored hash was
Argon2id with a per-token salt. Argon2id is a *password* hash. It's slow and
memory-hungry on purpose, so that an attacker who steals the hashes can't
try billions of guesses at short, human-chosen passwords. Our secrets aren't
passwords: they're 256 random bits, and nobody can enumerate 2^256 guesses
however fast each one is. The slowness bought nothing, and every request
paid for it. One verification used about 19 MiB and tens of milliseconds
per stored token, so up to four ran at a time behind a process-wide
semaphore. In the V02 soak the API node served thousands of job-controller
requests an hour, and glibc kept part of that freed memory resident (#892).
Measured on the same machine, verifying a bearer against a ten-token store
went from 177 ms to under 7 µs, and a burst of 40 verifications on four
threads stopped adding 57 MiB to peak RSS. A salt is pointless for the same
reason: it defends against precomputed tables of likely passwords, and there
are no likely 256-bit secrets. The trade only holds while every stored
secret is long and random, which is why issuing refuses anything else. A
stolen digest still doesn't reveal the token, because SHA-256 can't be run
backwards.

The change alters the stored format, so 0.2.1 starts a fresh cluster (state
`69`, see `src/compatibility.rs`) and tokens must be reissued.

**Default lifetime (shipped, F05 I3).** Without `--ttl-days`, a Deployer or
ReadOnly token expires after the leader's `[security.tokens]
default_ttl` (`"90d"` by default; `"12h"`-style hours and `"none"` are
accepted, and a bad value fails config load). `--no-expiry` opts out
explicitly and conflicts with `--ttl-days`. Admin tokens get no default
expiry (maintainer decision 6): if every Admin expired, nobody could create
the next one, and a non-empty store keeps the bootstrap window shut.
`relish wtf` warns about an Admin token whose secret is older than 90 days,
and `relish wtf` and `relish token list` warn about any token that has
expired or expires within 14 days (`sesame::token::TOKEN_EXPIRY_WARNING`).

**Names with a `[permission]` spec (shipped, decision 3).** Specs are keyed by
token name, so a token created under a name that already has one would
inherit it silently, for example after a revoke and re-create. `POST
/v1/token/create` answers `409` in that case unless the request sets
`inherit_permissions` (`relish token create --inherit-permissions`).

**Scope enforcement (shipped):** `--apps` and `--namespaces` restrict a token
on every route that names an app and namespace (`authorize_scoped`), filter
cluster-wide listings such as `/v1/status` and `/v1/images` to the scope, and
refuse routes that need cluster-wide authority (`require_unscoped`).
`/v1/events` filters too (#1125): a scoped token sees the events about apps
its scope allows, or about a namespace it names when it isn't limited to some
apps, and nothing that names no namespace. That's the stream a controller
reads; the dashboard's `/v1/ws/events` still refuses a scoped token. The Pickle
registry applies the same scope to repositories: a scoped token may push and
(on a routable listener) pull only repositories named `<namespace>/<app>` whose
namespace and app it covers, over Bearer and Basic alike; bare names such as
`api` are refused to it, and `/v1/build` destinations meet the same rule. The
internal service token and unscoped tokens are unaffected. See
`registry-pickle.md` §1.2 for the exact rule. The discovery and chaos reads
filter to the scope as well: `/v1/resolve` and `/v1/resolve/{name}` list only
in-scope services, `/v1/routes` only in-scope ingress routes (`RouteInfo`
carries the route's namespace), `GET /v1/fault` only workload faults on
in-scope apps (`FaultSummary` carries the fault's namespace), and
`GET /v1/build/{id}` answers only for a build whose destination repository
(`BuildRecord::repository`) is in scope. `GET /v1/fault?cluster=true` refuses a
scoped caller, since node faults belong to no tenant, and so does
`DELETE /v1/fault` without `service` (clear every workload fault) or with
`service` and no `namespace`: a scoped token clears faults one in-scope
service and namespace at a time. A workload's `api-token` JWT is a
scoped read-only token, so these are the rules a compromised container meets.

The dashboard follows the same scope, cookie or bearer. `GET /`,
`/ui/fragment/apps` and `/ui/fragment/nodes` list and count only in-scope
apps, and `/ui/node/{name}` lists only in-scope instances, trimming the peer's
answer (fetched under the service token) as `/v1/status?cluster=true` does.
The alert panel (`GET /` and `/ui/fragment/alerts`) and `GET /v1/alerts`
keep only alerts whose series names an in-scope app (`app` is
`<namespace>/<app>`, or a bare `app` beside a `namespace` label); an alert on
a series that names no app, such as a node's, is unscoped-only
(`ui::alert_visible`). These routes name no app, so the `{app}` source check
can't see them; `namespace_scoped_token_sees_only_its_namespace_on_the_dashboard`
and `namespace_scoped_token_sees_only_its_namespaces_alerts` cover them.

**Ingress hosts.** Wrapper routes a host's requests by longest path prefix
across every app on that host, so an app on a host can take requests meant for
another. Wherever app specs are written for a caller, a scoped token may put
an app on an ingress host only if every app already serving that host is in
its scope (`authorize_ingress_hosts`, `authorize_ingress_apps`): the leader's
apply path (`cluster_apply`), a manifest with jobs (`job_apply::apply`), and a
proposal when it's created (as the author), approved (as the approver) and
undone (the `before` specs, as the undoer). When the reaper approves a pending
proposal under a policy, it checks again as the author, whose scope it reads
from the stored token (`sesame::auth::context_for_principal`), against the
cluster at that moment. A conflict, or an author whose token is gone, fails
the proposal with the reason (`FailedReason::Refused`) and writes nothing. GitOps syncs only a repository an
unscoped admin configured, so it carries that authority and isn't checked. An app that already serves the host
keeps it through later applies, so an unscoped token can share a host across
namespaces on purpose. Unscoped tokens aren't checked: they may change any of
those apps anyway.

**Permission specs (shipped):** A `[permission.<token-name>]` block
(`config::PermissionSpec`, replicated as `DesiredState.permissions`) is an
additional allow-list on top of role and scope. It can narrow a token but never
widen it. A token with no spec is governed by role and scope alone, and the
internal system principal (node-to-node fan-out) is never gated. A browser
session carries its token's name, so it rides the same spec. The route matrix in
`src/bun/authz.rs` records, per route, the action a spec must grant
(`Route::permission`):

| Gate | Check | Routes |
|------|-------|--------|
| `App(action)` | `authorize_permission` on the path's app and namespace | logs (SSE, entries, cross-node query, WebSocket) → `logs`; app metrics and charts → `metrics`; delete, rollback, snapshot create, restore and delete → `deploy`; stop → `scale`; exec → `exec` |
| `Body(action)` | the same, per app the body names | apply (`deploy`, plus `host-exec` for host commands and host-path `source`s), deploy cancel (`deploy`); `/v1/build` → `deploy` on the destination repository's app, or cluster-wide for a destination with no namespace; fault inject and clear → `fault` on the target service, cluster-wide for a node fault or a clear that spans tenants, judged against the stored fault for a clear by id |
| `Cluster(action)` | `authorize_cluster_permission`: the action with `apps = ["*"]` and no `namespaces` | `/v1/logs/sql` → `logs`; `/v1/metrics*` store, rollups and cluster queries, `/v1/alerts`, the alerts fragment → `metrics`; secret rotation → `secret-write`; tokens, join tokens, upgrades, elections, decommission, image signing, log export, `[permission]`/`[namespace]` declarations and test leases (create, renew, release) → `admin` |
| `Filtered(action)` | the route answers without the parts the spec doesn't grant | `/v1/top` rows → `metrics` per app; dashboard alert panel → cluster `metrics`; app page charts → `metrics` on that app |

`admin` is a super-grant covering every other action. `secret-read` gates no
route, because no API route returns decrypted secret material: the agent
decrypts `ENC[...]` values straight into the instance environment. Two tests
keep the matrix honest: `every_gated_route_checks_its_permission_action`
statically finds each gated handler's check, and the table test in
`src/bun/api/permission_tests.rs` drives a real request per gated route and per
principal (every role, grant shape, session, scope, system and bootstrap),
asserting 403 exactly where the spec doesn't grant the action. Snapshots,
builds, faults and test leases joined the gated set in 0.2.0 (decision D5 in
[#674](https://github.com/reliaburger/reliaburger/issues/674)), with the new
`fault` action.

**The principal column (0.2.0):** each matrix row also names the least
principal it admits (`Public`, `AnyToken`, `Deployer`, `Admin`, `System`).
`every_route_refuses_callers_below_its_principal` drives every row as seven
callers (a read-only token, a user session, a service-token session, a scoped
Deployer, a Deployer, an Admin and the system principal) and requires a 401 or
403 from every caller ranked below the row, plus entry for a read-only token
on every `AnyToken` row; a second router with a real token store checks that
only `Public` rows answer a request with no credentials. Node-to-node routes
whose JSON message the probe doesn't build are listed exactly and covered by
`every_system_route_requires_the_system_principal`, a source check that their
handlers call `require_system`.

**Sessions and the system principal:** a dashboard session is always
read-only. One opened with the service token keeps the token name `__system`
but has the principal id `session:__system`, and
`sesame::auth::is_system_principal` requires both the name and the id to be
`__system`. `require_system` uses it, so a session never passes a node-to-node
route, whatever token it came from. The session cookie is `HttpOnly`,
`SameSite=Strict` and, when the API serves TLS, `Secure`.

**Bootstrap boundary (shipped):** An empty user-token store leaves protected
API routes open long enough to create the first cluster token. Bun contains
that window to an IP-literal loopback listener (`127.0.0.0/8` or `::1`). It
rejects wildcard and routable addresses, and also rejects hostnames rather than
resolving and checking one address before a later bind. Production Bun creates
the same explicit token store in standalone and clustered modes, so standalone
can't bypass the listener check by omitting council state. The check runs before
runtime, storage or observability startup in standalone mode.

**Rotation (shipped, F05 I3):**

```bash
$ relish token rotate ci-deploy [--grace-hours 24]
```

1. Only the leader mints. A follower forwards
   `POST /v1/token/rotate {name, grace_hours}` with the caller's own credential
   (#1506), and the leader repeats every check. The leader generates a new
   secret and hash, and reads the clock once.
2. It proposes `RaftRequest::RotateApiToken(TokenRotation)`, carrying the new
   SHA-256 digest, `rotated_at`, the new expiry (the token's previous lifetime
   length from now, or none) and `previous_valid_until` (now plus the grace,
   24 hours by default, capped at the old expiry; `None` for a zero grace).
3. The state machine (`sesame::token::apply_rotation`) moves the old hash into
   `ApiToken::previous_secret` and installs the new one. A second rotation
   replaces the previous secret, so at most two secrets work. Unknown names
   and `rbtest-` lease tokens are refused; the last Admin may rotate.
4. Validation tries the current secret, then the previous one until its
   `valid_until`; past that it answers `401 token rotated`. The old secret
   authenticates as its own principal (the digest of its hash), so last use,
   audit events and browser sessions opened with it stay separate, and those
   sessions end when it does.
5. The node the client spoke to installs the rotation in its own token store
   at once, by copying the stored record from its replica, so the record also
   says what became of the old secret. A follower finds the record by hashing
   the secret in the leader's answer and waits up to two seconds for its
   replica. A follower lagging further answers anyway: the new secret gets a
   `401` there, and the old one keeps working there even after a zero grace,
   until its replica catches up. The others pick the rotation up on their
   five-second refresh. The leader records a `token.rotated` audit event with
   the caller and the grace end, never the secret. Role, scope and the
   `[permission]` spec stay with the name.

If the leader doesn't answer a forwarded rotation within 20 seconds the caller
gets a `504`, and the rotation may have committed with its new secret lost.
Rotating again isn't a clean retry: the lost secret becomes the previous one,
so the secret clients still hold stops at once whatever the grace. The error
says to check the token's created time in `relish token list` first.

**Revocation (forwarded by #1506):** `POST /v1/token/revoke {name}` commits
`RaftRequest::RevokeApiToken { name, now_unix_ms }` on the leader. The state
machine refuses to remove the only Admin token, and the last unscoped Admin
that hasn't expired at the entry's `now_unix_ms` (the proposer's clock, as the
sweep's), so a store is never left with only Admins that can't manage tokens
(#2014). A follower forwards
the revoke with the caller's own credential. Authentication reads each node's token store, so the
node the client spoke to also drops the token from its store before it answers
(`drop_revoked_token`), by name, as the state machine does. It first waits up
to two seconds for its replica to apply the removal, because the five-second
refresh copies the replica over the store and would otherwise put the token
back. The refresh leaves the store alone if the store changed after it read the
replica (`replace_tokens_unless_changed`), which covers a refresh already in
flight; it doesn't hold the store's lock across that read, because every
authenticated request would then wait on the state machine's. A follower
lagging past the two seconds still drops the token, but a refresh can restore
it until its replica catches up, so the answer says the node is behind. The
other nodes drop the token on their refresh, within five seconds. A forwarded
revoke the leader doesn't answer within 20 seconds is a `504`, and repeating it
is safe.

**A node cut off from the council (#2822):** each node checks a bearer against its own token list, with no round trip, so a node partitioned from the council goes on using the list it had and can't know a token created since. Before 0.3.6 it called such a token `401 invalid token`, which sent agents hunting for an auth problem. Now a token the list doesn't hold gets `503 can't verify credentials while partitioned from the council` (a fixed message, with no partition timing for an unauthenticated caller) when the node is out of touch (`CouncilNode::out_of_touch_for`): a node with a Raft seat that hasn't had a leader's AppendEntries for two election timeouts (four seconds by default), a leader whose quorum hasn't answered for as long, or a node with no seat whose last copy of the leader's view is more than 15 seconds old. Only the status and reason change: the token is refused either way. The 503 is audited like a 401: on an audited route it writes an `api.refused` record with reason `unverifiable` and a `council_silence_seconds` detail, through the same per-source refusal limiter, so guessing tokens at a cut-off node isn't quiet. The check reads only `watch` channels (the leader contact, the replica's published token list, the time of the last leader view), never the state machine's lock, so a flood of unknown bearers can't queue behind an apply or a snapshot. A token revoked through the cut-off node itself also gets the 503, though that node knows it's gone; that's honest but imprecise, and the message promises no retry. A malformed bearer, an expired token and a rotated-out secret stay `401`, since no list could change those answers. A token the cut-off node's list does hold still works there: the list is trusted as it stands, with no staleness bound, so a token revoked after the cut keeps working on that node until it rejoins and refreshes.

**Expiry:** A token with a set `expires_at` is rejected at authentication time once that time has passed (a `401 token expired`). A token with no expiry is never rejected on age grounds. Revocation is explicit via `relish token revoke`.

**Verification cost in 0.2.0 (#945):** 0.2.0 ran Argon2id against the stored hashes on every bearer request, on the blocking pool, at most four at once. One hash at the default cost needs 19 MiB of working memory, and from glibc's heap those blocks stayed in its per-thread arenas after they were freed: the API node of the 0.2.0 candidate 4 soak held about 1 GB on a 2 GiB VM in 19 MiB steps. 0.2.0 fixed that by hashing into a private anonymous mapping, unmapped when the hash finished. 0.2.1 verifies with SHA-256 instead (see "Why SHA-256, not Argon2id" above), which needs no working memory, so the mapping, the permits and the 0.2.0 counting-allocator test (`tests/auth_memory.rs`) went with Argon2.

**Expiry sweep (shipped, F05 I2):** every hour (`bun::token_sweep::TOKEN_SWEEP_INTERVAL`) the leader proposes `RaftRequest::SweepExpiredApiTokens { now_unix_ms }`, but only when its own copy of the store has something due, so a quiet cluster writes nothing. The state machine decides what to remove from the entry's `now_unix_ms` alone (`sesame::token::tokens_to_sweep`), so every replica removes the same tokens: those whose `expires_at` plus a 24-hour grace (`EXPIRED_TOKEN_GRACE`) is past. Two rules override that, because an empty store is the bootstrap window in `auth_middleware`: the last Admin is never removed (if every Admin is due, the one that expired most recently stays, ties to the greater name), and the store is never emptied (with no Admin, the most recently expired token stays). The reply, `CouncilResponse::ApiTokensSwept { removed }`, lets the leader record one `token.expired_swept` audit event per token with principal `system`. A store whose every token has expired is not empty, so it still refuses anonymous requests (tested).

**Last use and the listing (shipped, F05 I2):** when `auth_middleware` authenticates a bearer token or a session cookie, it records "now" against the token's principal id in a node-local map. Nothing goes through Raft: a write per request would turn reads into log entries. `GET /v1/token/list` returns each token's name, principal id, role, scope, `created_at`, `expires_at` and `last_used`; the node asked fans out to every live member with `local=true` (allowed to the system principal only in that form; every other caller still needs an unscoped Admin), keeps the latest `last_used` per principal and names silent members in `warnings`. A restarted node forgets its share, so `last_used` can only under-report.

**Rate limiting:** Each API request checks the token's `rate_limit_rps`. A token-keyed sliding window counter (in-memory on the API-serving node) tracks request counts. Exceeding the limit returns HTTP 429 with a `Retry-After` header.

### 5.5 Secret Encrypt/Decrypt

**Encryption (client-side, offline):**

```bash
$ relish secret encrypt --pubkey age1qy8m5kz... "my-secret-value"
ENC[AGE:YWdlLWVuY3J5cHRpb24...]
```

> **Status:** `relish secret pubkey`, `relish secret encrypt` and `relish secret rotate` (start and `--finalize`) are all implemented. Rotation drives `RaftRequest::RotateSecretKey` / `FinalizeSecretRotation` through the council state machine. Each takes `--namespace` and means the `default` namespace without it: every namespace has its own key, and the CLI never prints or rotates the cluster-wide one (F05 I4, #3409, see the namespace keys note below).

The `relish` CLI uses the age public key to encrypt. No cluster access required. The ciphertext is embedded in the TOML app configuration and checked into git.

**Decryption (Bun, at workload start):**

1. Bun reads the app configuration (from Lettuce/git or direct deploy).
2. For each env var value matching `ENC[AGE:...]`, Bun requests decryption from the council.
3. The council decrypts using the namespace's age private key, never the cluster-wide one.
4. The plaintext is returned over the mTLS channel.
5. Bun injects the plaintext as an environment variable. The runtime needs the full launch spec on disk to start and adopt the instance, so plaintext reaches disk only in root-only files (mode 0600, in owner-only directories): the runc bundle's `config.json`, deleted when the instance retires; the agent's adoption record, removed with the instance; and the runtime's own launch intent. Retiring the intent cuts every environment entry down to its variable name, so a retired intent keeps no value (`OciSpec::without_environment_values`); recovery compares a spec with an intent's copy through `OciSpec::matches_journal`, which accepts the scrubbed form.
6. A decryption audit event is logged: which secret, which app, which node, timestamp.

**Reading a spec back (#1322, #2857):** the spec read (`GET /v1/apps/{app}/{namespace}/spec`, `bun::spec_read`), the deploy history route, the dashboard's env page (`brioche::types::safe_env`) and a proposal's diff never return a secret, whatever the token's role, and all decide by `spec_read::why_secret`. An env value is replaced with `[redacted]` when it is `ENC[AGE:...]` (reason `encrypted`); when `redact::is_secret_env_name` matches its name, a rule wider than the log redactor's: `pass`, `secret`, `credential`, `auth`, `dsn`, `webhook`, `salt`, `pepper`, `signature`, `cookie`, `session`, `private` or a connection string anywhere in the name, or a word `pw`, `pwd`, `sig`, `token` or one ending in `key` unless `id`, `file` or `path` follows (`secret_name`); or when `redact::looks_like_credential` matches its value: anything `redact_secrets` would change, a vendor token prefix, a Slack or Discord webhook, `AccountKey=`, `Pwd=`, `sig=`, `X-Amz-Signature=`, a JSON `"pass"` or `"auth"` field, or one random-looking token of 24+ mixed-case base64 characters at 3.5+ bits per character, or 32+ hex digits (`credential`). Plain config is shown. Inline config file content always goes (`config_file`), and command, argument and script words lose what the rules recognise. `[security] spec_redaction = "all"` hides every env value (`strict`). The strictest setting among the nodes an answer passes through wins: the view carries the `mode` it applied, a follower re-redacts the leader's answer with `spec_read::reredact`, and the history answer carries each node's setting so the collecting node redacts every entry with the strictest. A proposal's diff takes its changed paths from the specs as they are and its values from both specs run through `redact_spec` with the building node's setting (#2861), so sidecar, init and config file secrets are hidden too; the dashboard uses its own node's setting. A `PROVIDER[...]` reference always stays. The answer lists each hidden path in `redacted` and why in `reasons`. A proposal's shown revisions (`revisions` in its view, and the revision a rollback summary names an end by) hash the spec after `redact_spec` under `"all"`, never the raw spec (#2865): the raw hash's 48-bit prefix let a reader, who sees every other byte, test guesses at a weak secret offline. The raw-spec revision stays internal, for the approval's conflict check; a compacted proposal shows empty revisions. **Limitation:** a secret kept as plain text under a bland name with no recognisable shape is shown in the default mode; encrypt it, take it from a provider, or set `"all"` on every node.

**A key per namespace (F05 I4, by default since #3409):** every namespace has its own age keypair, wrapped with HKDF like the cluster key, and its values decrypt **only** with that namespace's keys (`SecurityState::decryption_keypairs`). There is no fallback to the cluster-wide key, or a cluster-sealed value would open in every namespace; a namespace with no key opens nothing. There's no setting: `NamespaceSpec::secret_key` is gone.

*Where the key comes from.* Raft apply must be deterministic, so the state machine can't generate a key. The proposer does. `CouncilNode::write` asks the request which namespaces it declares or puts a workload in (`RaftRequest::namespaces_named_in`: namespace, app and job writes, bare or inside a GitOps write or a fence, and the apps of a proposal being applied or undone, which the request names only by id and the proposer reads from its applied state), generates generation 0 for each one that has no key in its applied state, and proposes `RaftRequest::WithNamespaceKeys { keys, change }` in place of the request. The state machine adopts each key whose namespace still has none, then applies `change`, so the namespace and its key commit in one entry and no replica ever holds one without the other. Two entries can carry a key for the same namespace, because the proposer's applied state can trail the log: the first applied wins on every replica and the second is dropped. A `change` that changes nothing (a refusal, or a policy, lease or revision fence that moved) leaves no key behind. `relish init` creates the `default` namespace's key beside the cluster's.

*The catch-up.* A node with no wrapping key can't wrap a private key, and a new kind of write could be missing from `namespaces_named`. So the leader's `bun::namespace_keys` loop still runs every five seconds: it looks for namespaces in use (`default`, declared ones, and those an app or a job definition lives in) with no key, and gives each one its key on a `Noop`. It re-seals nothing: a value applied before the key existed can't have been sealed for it, and translating a cluster-sealed value would be the fallback under another name. 

*The audit event.* Each first key records `secret.namespace_key_created` once, with principal `system` and a `created` detail: `with the namespace` or `after the namespace` (the catch-up). The state machine records nothing, since every member applies the entry. The node that proposed the key does: after its write returns, `CouncilNode` checks that the key it carried is the one adopted and queues a `NamespaceKeyCreated`, and `bun::namespace_keys` turns each into an event. A proposer whose caller stopped waiting for the write (`WriteTimedOut`) never queues it, so that key goes unrecorded.

*A node that hasn't seen the key.* A voter's replica trails the log by a moment, and a node with no Raft seat reads the leader's security view every five seconds. `sesame::secret::namespace_keys` tells three cases apart: the namespace has no key in this node's security state (`Missing`), it has one that this node's master key doesn't unwrap (`Unwrappable`), or there are identities to try. The launch-spec check runs on the agent loop and can't wait there, so on `Missing` it calls `CouncilNode::request_security_refresh`, which wakes the security refresh at once, and answers `BunError::SecretKeyPending`. The deploy worker, off the loop, asks again every 250 ms for up to 15 s (`retry_while_key_pending`), for a first start and a rolling replacement alike. Every look asks for a refresh, so `request_security_refresh` lets one request through a second for the whole node (`SECURITY_REFRESH_REQUEST_INTERVAL`): an app with an instance on every node would otherwise have every node asking the leader four times a second. A rollout that stops instances before it starts their replacements does the waiting first (`DeployOps::await_secret_key`, a check that touches nothing), so the old instances serve while it waits and a key that never comes stops nothing. A share change doesn't wait: the replicas that leave a node retire whatever happens to the ones that arrive, and an arriving replica waits for its key where it starts. After that a first start fails with `namespace X's secret key hasn't reached this node after 15 s; the launch will be retried`, and the placement reconciler retries it (`cluster::orchestrate`, `DeployBackoff`: 5 s, doubling to 300 s). A rolling replacement fails with `cannot start ID: namespace X's secret key hasn't reached this node after 15 s`, which aborts the rollout as any failed replacement does: the node keeps its old instances and the leader marks the version `RolloutFailed`, which holds until the spec changes or is rolled back (the same spec applied again isn't retried). That is too harsh for a late key, and is left as it is for now: it takes a node that got its assignment but no security view for 15 s. A job task waits the same 15 s in `bun::namespace_keys::wait_for_namespace_keys` and then fails the attempt as a launch failure, retried only within the job's `max_attempts`. A restart after a crash reuses the instance's stored launch spec and never reaches this check. `Unwrappable` is refused at once, with its own words, and never says "retried".

*Asking for the key.* `GET /v1/secret/public-key?namespace=X` serves the namespace's active public key. A node that finds none doesn't answer on its own replica's word: a follower forwards to the leader, and the leader confirms it leads and looks again (#3389). Then it answers 404 for a namespace nothing has named ("apply a config with a `[namespace.X]` section") or 503 for one in use whose key the catch-up hasn't made yet. It never answers with the cluster's key. Without `?namespace=` the route still serves the cluster's key; `relish secret pubkey` always names a namespace.

*What a refusal says.* A value that none of the namespace's keys opens fails the deploy closed, with `failed to decrypt secret "NAME": it isn't sealed for namespace X's key (a value sealed for the cluster's key or another namespace's doesn't open here); seal it again with the key from relish secret pubkey --namespace X` (`sesame::secret::not_sealed_for`). Age ciphertext doesn't name its recipient, and nothing tries the cluster-wide key to find out, so the message names every cause. An app and a job get the same words. The check is at launch, on the node; apply and GitOps sync don't decrypt.

*Rotation.* Rotation and finalise are per namespace (`relish secret rotate [--finalize] --namespace X`, `POST /v1/secret/rotate {"namespace": "X"}`), refused for a namespace with no key, and limited to unscoped Admins.

*What still uses the cluster-wide key.* Nothing decrypts with it. `relish init` still creates it, `POST /v1/secret/rotate` with no `namespace` still rotates it, and `GET /v1/secret/public-key` with no `namespace` still serves it. It's kept until the pre-1.0 format review decides whether to remove it.

*Export and import.* `relish cluster export --seal-to` opens each value with its namespace's keys; `relish cluster import --key` seals each to its namespace's key on the new cluster. A namespace the export's `cluster.toml` doesn't declare has no key there until something names it, so the import declares it (an empty `[namespace.X]`, no quota) before sealing.

**Limitation:** until the master key is split (F03b), every node holds the master key and can unwrap every namespace's key, so the boundary is against other tenants' tokens and workloads, not against a compromised node.

**Key rotation (`relish secret rotate`):**

1. Generate a new age keypair.
2. Store the new keypair in Raft, marking the old keypair as `read_only = true`. Starting a second rotation while one is un-finalised is refused (idempotent retries of the same rotation, deduped on the generation number, are accepted).
3. The cluster now accepts ciphertexts encrypted with either key; new encryption always uses the newest non-read-only generation.
4. The operator (or CI) re-encrypts all secrets with the new public key and commits to git. Each applied `AppSpec` records which generation seals its encrypted values (`SecurityState.secret_seals`, keyed `namespace/app/ENV_KEY`) — age ciphertext does not disclose its recipient, so write time is the only moment this is knowable.
5. Once all `ENC[AGE:...]` values use the new key, the operator runs `relish secret rotate --finalize` to delete the old keypair. Finalise verifies the seal records first: any secret still sealed under an older generation — or with no record at all — refuses the retirement and is named in the error, so the key that can decrypt it is never deleted early.

### 5.5a Exec Secret Providers (#1123)

An app env value `PROVIDER[name:path]` names a secret kept outside the cluster. `config::EnvValue::Provider` holds the parsed `sesame::secret_provider::SecretReference`; a value starting with `PROVIDER[` that doesn't parse fails deserialisation, so apply refuses it, and `validate_job` refuses provider values in jobs (the job runtimes don't call providers). The reference, not a secret, is what Raft stores.

**Node config.** `[secret_providers.<name>]` in `node.toml` (`SecretProviderConfig`): an absolute `binary`, `timeout_secs` (default 5, 1..=60), `max_output_bytes` (default 64 KiB, up to 1 MiB) and the provider's `env`. The table is the allowlist; `NodeConfig::validate` checks each entry at startup. `SecretProviders` (an `Arc`'d map) goes to the agent through `set_secret_providers`.

**Placement.** `NodeCapabilities::secret_providers` lists the names a node runs, in its capability report. `WorkloadRequirements::secret_providers` collects the names an app's env uses, and `meat::filter::node_can_run` requires them to be a subset, so the scheduler only places a provider-backed app where its providers exist (`UnplacedReason::NoCapableNode` otherwise).

**Resolution at launch.** `grill::oci::build_env_with_decryptor` passes a provider value through as `KEY=PROVIDER[...]`. Just before the runtime creates the instance, on the deploy worker or restart task (never the agent loop), `bun::agent::launch::create_with_secrets` resolves each such entry through `SecretProviders::resolve_env` and hands the runtime a resolved copy. The supervisor keeps the unresolved spec, so every restart calls the provider again. Init containers get the resolved environment of the app they precede, and a reference in an init container's own `env` resolves the same way on the deploy worker.

**Protocol, version 1.** Bun spawns the binary with `env_clear()`, a default `PATH` plus the configured `env`, cwd `/`, stderr discarded, `kill_on_drop` and its own process group. It writes one JSON object on one newline-terminated line to stdin and closes it: `{"version":1,"provider","path","namespace","app","instance","variable"}`. It reads at most `max_output_bytes + 1` bytes of stdout while waiting for exit, all inside `tokio::time::timeout(timeout_secs)`. Once the provider exits, reading gets 100 ms more rather than waiting for end-of-file, because a leftover child, or on macOS a process spawned concurrently that inherited the pipe before `FD_CLOEXEC` was set, can hold the write end open. The answer is `{"version":1,"value":"..."}` with exit 0, or `{"version":1,"error":"..."}`. Unknown fields are ignored.

**Failure.** Every failure is a `ProviderError`: not configured, spawn failure, pipe I/O, timeout, output over the cap, unsuccessful exit (status or signal), malformed answer, unsupported version, a provider `error` (kept to one line of at most 200 characters), or a value holding NUL. A timeout or oversize answer `killpg`s the provider's group, so its children die too. A spawn failure, pipe I/O error, timeout or unsuccessful exit is transient: `resolve_env` asks again up to `RESOLVE_ATTEMPTS` (3) times in all, pausing 250 ms and then 500 ms, and keeps the last error; every other failure is returned at once (#1308). The error, wrapped in `SecretResolutionError { variable, problem }`, becomes `LaunchProblem::SecretUnavailable`, the same launch refusal a missing binary produces (#881): the fresh path records it as the instance's `launch_failure`, shown as the instance `reason` in `/v1/status` and `relish wtf`; a restart refusal is terminal without spending the restart budget; a rollout's replacement fails the rollout and leaves the old instances serving. In a cluster the placement reconciler's deploy backoff retries a failed fresh deploy.

**What never leaks.** Nothing in `secret_provider` logs. The response type isn't `Debug`. A JSON parse error's text isn't kept, because serde quotes the input; malformed answers carry a fixed reason. The provider's stderr is discarded. The resolved spec reaches disk only where an `ENC[AGE:...]` plaintext already does (5.5, step 5).

### 5.6 Raft Log Encryption

> **Status: log entries encrypted, keyed by the master key; snapshot plaintext.**
> `council::durable_log` routes entry values through `sesame::raft_encryption`
> (HKDF derivation from the cluster master key with a per-entry salt,
> AES-256-GCM seal/open) whenever `open_with_key` is given that key. The master
> key is stored on the node, so this protects a stolen disk or copied log, not a
> node whose root is compromised. `snapshot.redb` (token hashes, wrapped keys,
> desired state) is written in plaintext; encrypting it with a TPM- or
> identity-derived key is deferred to #1775.
> Encrypted entries carry a one-byte marker and a per-entry salt+nonce; a
> plaintext entry (leading `{`) still decodes, so plaintext and encrypted logs
> interoperate and a keyless/dev cluster stays plaintext. An encrypted entry
> opened without the key errors rather than reading as empty (CP3-safe). Vote and
> log-id metadata remain plaintext postcard (not app data). The HKDF *wrapping* of
> sensitive keys inside the log (step 5) ships as before. TPM sealing (step 2) is
> still not implemented.

On each council node (intended design; step 1 differs today, see the status note):

1. At startup, derive the AES-256-GCM encryption key via HKDF:
   - **Input keying material:** the node's certificate private key (DER bytes). Today it's the cluster master key.
   - **Salt:** a random 32-byte salt stored alongside the Raft log on disk. Today each entry carries its own salt.
   - **Info:** `"reliaburger-raft-log-encryption-v1"`.
2. If a TPM is available, seal the derived key to the current PCR values. The key can only be unsealed on the same hardware with the same boot state.
3. All Raft log writes are encrypted with AES-256-GCM using the derived key. Each entry gets a unique nonce (96-bit counter, never reused).
4. On read, entries are decrypted in memory. The decrypted Raft state exists only in memory.
5. Sensitive keys within the Raft log (age private key, intermediate CA private keys) receive an additional wrapping layer via HKDF, so even if the Raft log encryption is somehow bypassed, these keys remain protected.

### 5.7 CRL Distribution

> **Status: the check ships; revocation by serial is planned (#362).** What
> runs today:
>
> - `SecurityState` in Raft holds the CRL and the retired node ids.
> - Every node refreshes its copy from its Raft replica (or the leader's view)
>   every `SECURITY_REFRESH_INTERVAL`, five seconds (`src/bin/bun.rs`), and
>   caches it in memory (`CrlHandle` in `src/sesame/mtls.rs`).
> - Every inbound mTLS handshake, and every use of a long-lived Raft
>   connection (#928), checks the peer's chain: a certificate naming a
>   retired node id is refused whatever its serial, and so is any serial on
>   the CRL.
> - `relish decommission-node <node> --workloads-stopped --reason "..."` is
>   the supported way to expel a node. It retires the node's id, so its
>   certificates are refused within one refresh, and the node can only come
>   back through fresh enrolment.
>
> Nothing adds a serial to the CRL yet: `RevokeCertificate` has an apply arm
> but no caller. The steps below are the planned `relish ca revoke` flow.

1. An operator runs `relish ca revoke --node node-07` *(planned, #362)*.
2. The leader adds the node's certificate serial number to the CRL in Raft.
3. Each node picks up the updated CRL at its next five-second refresh from Raft. (An earlier draft distributed it over the reporting tree; it doesn't.)
4. Each node caches the CRL in memory.
5. On every inbound mTLS handshake, the node checks the peer's certificate serial against the CRL. If the serial is present, the handshake is rejected.
6. The revoked node is effectively expelled from the cluster. It cannot communicate with any other node. It must re-join via a new join token.

**CRL propagation time:** at most one refresh interval, five seconds, after the Raft entry commits on a node's replica. The CRL is small -- just a list of serial numbers and metadata.

### 5.7a Workload Signing-Key Rotation (#709)

`SecurityState` holds one active OIDC signing key (`oidc_signing_config`) and
zero or more retiring ones (`retiring_oidc_keys`).
- **Rotate.** `POST /v1/identity/signing-key/rotate` (`relish identity
  rotate-signing-key`) is leader only: an unscoped Admin with cluster-wide
  `admin`, never the service principal, and a follower answers 421. The
  leader generates the new Ed25519 key, because Raft apply must be
  deterministic, wraps it like every other key, and proposes
  `RotateOidcSigningKey { signing_key, retire_after_unix_secs, now_unix_secs }`.
  Applying it moves the old key's public half to `retiring_oidc_keys` with
  `not_after = retire_after`. It drops any retiring key already past its
  window as of `now_unix_secs` (the proposer's clock, so every replica drops
  the same ones), and it makes the new key active. It's refused when the
  cluster has no key.
- **The window.** `RETIRING_KEY_WINDOW_SECS` is 4,500 s: the JWT age ceiling
  (3,600 s), clock skew (300 s) and 600 s for a late refresh. Every token the
  old key signed has expired by then.
- **Verify.** `oidc::verifying_keys` is the active key plus each retiring key
  whose `not_after` hasn't passed. `verify_jwt_with_keys` picks the key by the
  token's `kid`, and refuses an unknown `kid` before it checks any signature.
  Each node's `WorkloadJwtVerifier` holds that set in a `watch` channel, so
  the synchronous auth middleware reads it without a lock. Bun refreshes it
  from the replica every 5 s.
- **Publish.** `/v1/identity/jwks` lists the same set, active key first.
- **Retire.** The leader's hourly token sweep proposes
  `RetireOidcSigningKeys { now_unix_secs }` when a retiring key's window has
  ended, and writes nothing when none has. Verifiers have already stopped
  accepting the key by then, so the sweep only keeps state tidy.
- **Audit.** `identity.signing_key_rotated` records both key ids and the
  window's end; `identity.signing_key_retired` records the retired id, as the
  system.

Rotating the signing key doesn't help against a leaked master key, which
unwraps the new key too (§5.12 is the plan for rotating the master key).

### 5.8 CA Rotation

> **Status: intermediates implemented (F04 R1–R4, #362); root rotation planned.** The council state can hold
> several CAs per role. Each has a `CaState` (`Active` or `Retiring { until }`);
> `SecurityState::active_ca(role)` is the one that signs and
> `trusted_cas(role)` is every one a verifier accepts. Two Raft requests drive
> a rotation, the same shape as secret rotation:
>
> - `CaRotationBegin { role, ca }` adds `ca` as the active CA (generation + 1,
>   signed by the active root, wrapped key present) and marks the old one
>   `Retiring` until the longest leaf it could have signed expires. A second
>   rotation of the same role is refused until the first is finalised; a retry
>   of the same generation changes nothing. Root rotation is refused for now.
> - `CaRotationFinalize { role, now_unix_ms }` drops the retiring CA. For the
>   Node CA it's refused while any node's latest leaf
>   (`SecurityState::node_leaves`, recorded when the council allocates the
>   serial) came from the retiring CA; workload and ingress leaves aren't
>   tracked one by one, so for those it's refused until the window ends.
>
> Every verifier trusts the whole set (F04 R2). A node's identity carries a
> `TrustSet` (every trusted Node CA and root); the mTLS server and client
> verifiers, renewal's `validate_peer`, the join bundle and `GET
> /v1/cluster/ca`, keyless image signatures and the workload `ca.pem` all try
> each trusted CA. Bun's security refresh installs the council's trust set
> every five seconds through `LiveNodeIdentity::adopt_trust`, which persists
> it and refuses any set that isn't the council's or that drops the node's own
> issuer; listeners read it on every handshake, so it applies without a
> restart. The ingress resolver rebuilds when the active Ingress CA changes.
>
> The `relish ca` family has `ca backup` and `ca verify` (F04 R3): the
> operator-held root backup that `relish init` writes, sealed to a passphrase
> or an age recipient and checked offline for key match, expiry and
> fingerprint. `ca backup --from` only re-seals an existing backup; since
> #709 nothing on a node can open the root, so there's nothing to read it
> from. Finalising a secret rotation retires every old age key, generation 0
> included. `ca rotate` rotates an
> intermediate (F04 R4, below). There is no `ca rotate --root` yet (R5).
> (Certificate *revocation* via the CRL — §5.7, `RaftRequest::RevokeCertificate`
> — is separate and does ship.)

**Intermediate CA rotation (`relish ca rotate --role node|workload|ingress --root-backup <file>`, F04 R4):**

1. **Prepare** (`POST /v1/ca/rotation/prepare {role}`). The leader generates the new P-256 key, wraps it with the master key and proposes `RaftRequest::CaRotationPrepare { role, generation, csr_der, private_key_wrapped }`. Applying it stores a `PendingIntermediate` (one per role; a second prepare replaces the first) and allocates the certificate's serial from `next_serial`, so it can't collide with a revoked serial. Refused for the root, for a role mid-rotation and for a generation other than the active one's plus one. The answer carries the CSR, generation, serial and the active root's fingerprint.
2. **Sign** (on the operator's machine). `relish` opens the R3 backup, checks its fingerprint against the one the council sent, and signs the CSR with `ca::sign_intermediate_csr`: only the CSR's public key is used; name, path length 0, key usages and five-year lifetime are fixed per role and clamped to the root's validity. Like every issued certificate, it carries an authority key identifier equal to its issuer's subject key identifier. The root key never reaches the cluster.
3. **Begin** (`POST /v1/ca/rotation/begin {role, certificate_b64}`). The leader checks the certificate with `ca_rotation::intermediate_from_signed` (pending CSR for the role, same public key, allocated serial, CA certificate, signed by the active root), builds the `CertificateAuthority` with the pending wrapped key and proposes `CaRotationBegin`, which clears the pending CSR. Both CAs are trusted; new leaves come from the new one.
4. **Re-issue.**
   - *Node:* each node's renewal worker checks its replica every 5 s. Once its live identity holds exactly the council's trust set it sends `POST /v1/cluster/trust-ack {node_ca_fingerprints}` (node-to-node, TLS-peer authenticated); the leader refuses unless every trusted Node CA is listed, then proposes `AcknowledgeNodeTrust { node_id, generation }`, which raises `NodeLeafRecord::trust_generation` (never lowers it; a join starts at the active generation). When every live node has acknowledged, nodes renew early (`ca_rotation::early_renewal_due`) one at a time in node-id order, each after every earlier node holds a new-CA leaf, or after its slot (`EARLY_RENEWAL_STAGGER`, 60 s per place from the new CA's issue time) if one is stuck.
   - *Workload:* Bun renews a workload's identity early once its `ca.pem` differs from the bundle the council's trust set gives (`workload_trust_bundle`, compared on every rotation tick by `check_identity_rotation`). So within about a minute of begin, every running workload trusts both CAs and holds a new-CA leaf, and within about a minute of finalise its `ca.pem` drops the retired CA (#2758). `BundleRenewals` bounds this: each instance's turn comes at its own offset (a hash of its id) into a 60 s window, an identity younger than 60 s isn't renewed for a mismatch, and an instance is renewed for a mismatch at most once every 5 minutes. That spreads the leader's signings (a confirmed read, a serial write and a signature each) and keeps a node whose view stopped refreshing from re-signing every tick. Before this, a workload waited for its 30-minute rotation either way, and after finalise still trusted the retired CA for up to half an hour.
   - *Ingress:* the resolver reload (R2) re-mints route certificates from the new CA within 5 s.
5. **Finalise** (`POST /v1/ca/rotation/finalize {role}`, `relish ca rotate --role R --finalize`). For the Node CA, refused while any live (not decommissioned) node hasn't acknowledged the active generation or hasn't yet shown the leader a leaf from a newer CA, naming the nodes. A node shows its leaf by authenticating its trust acknowledgement with it: the leader records the generation of the Node CA that signed the presented leaf (`AcknowledgeNodeTrust::leaf_generation`, `NodeLeafRecord::installed_generation`), and the node acknowledges again whenever its live leaf is newer than that record. An allocated serial alone doesn't count, because a renewal whose answer was lost leaves the node holding only its old leaf (#2720). For Workload and Ingress, refused until the retiring window ends (an hour, 90 days). Then the retiring CA is removed.

   A renewal swaps the leaf a node presents on its next handshake, not on the connections its clients already pooled: those still carry the leaf the node renewed away from. After finalise, no trusted Node CA vouches for that leaf, so every API handler that checks the TLS peer would refuse each request on such a connection, and the connection would stay open. That's what took cross-node routing down in #2713: the placement polls failed until the pooled connection happened to close, and the view lease lapsed after 60 s. So the API's outermost layer (`refuse_stale_tls_peer`) re-checks each request's TLS peer leaf against the council's current trust set, and refuses a leaf nothing trusts any more with 403 and `Connection: close`. The client's next request handshakes again with its current leaf, so a node loses one poll, not its lease.

   That closes one connection per refused request, and a client can pool several. A follower relaying six callers' requests to the leader at once holds six connections, and each of them was refused once after finalise; the follower relayed every 403 to its caller (the 8-hour rehearsal on 7 December 2026, #2713). So the clients are fixed too. `ClusterHttp::live`, which Bun's cluster client and its registry forwarder use, remembers the serial of the leaf it was built for. When the node renews, the next request builds a new `reqwest` client, and the old one's pool, with every connection that handshook with the old leaf, goes when its last in-flight request ends. Finalise needs every node on a new-CA leaf first, so by then no request goes out with the old leaf, and the server's 403 with `Connection: close` stays as a backstop. Clients that make a fresh connection per request (the renewal worker, the security view fetch) never had the problem. Bun's registry client, which the Pickle P2P pulls, replica copies and heal loop share, was built once for the node's life, so its connections kept the retired leaf after finalise without any refusal: the Pickle router authorises by the service token and doesn't re-check the peer's CA. It's built with `ClusterHttp::live_with_default_bearer` now, which rebuilds the client, service-token header included, after each renewal, and its users take a client per pull, copy or heal tick (#2770).

All three admin routes need an unscoped Admin user (never the service principal) with the cluster-wide `admin` permission, and must reach the leader: a follower answers 421 naming it. Each step records an audit event (`ca.rotation_prepared`, `ca.rotation_begun`, `ca.rotation_finalised`).

**Root CA rotation (`relish ca rotate --root`):**

1. The operator provides the sealed root CA backup file.
2. The old root CA key is decrypted.
3. A new root CA keypair is generated.
4. New intermediate CAs are generated and signed by the new root.
5. The old root cross-signs the new root (creating a cross-certificate for transition).
6. During the transition period, both old and new root CAs are trusted.
7. The new root CA key is sealed and backed up. The old root CA key is discarded.

### 5.9 Egress Allowlist Processing

Current status: egress enforcement is opt-in per app. With no `[app.NAME.egress]`
block, Bun allows external egress. Once an app declares a non-empty allowlist,
the following contract applies and there is no warning-only fallback.

Jobs take the same `[job.NAME.egress]` block, with the same contract (D26).
The agent programs a job's cgroup before it starts, and a delegated task's
namespace lease programs the task cgroup (a reusable executor's `task`
cgroup) before its command runs. The egress policy is part of the reusable
executor profile key, so commands with different policies never share an
executor. Host (`runtime = "process"`) jobs and apps refuse an allowlist.

When Bun processes an app's `[app.NAME.egress]` block:

1. Each entry is parsed: exact IPv4/IPv6 destinations (`1.2.3.4:443`, `[2001:db8::1]:443`), CIDRs (`10.0.0.0/8:443`, `[2001:db8::/32]:443` — host bits rejected), or hostnames resolved via DNS keeping both A and AAAA records.
2. On runtimes that honour the OCI `cgroupsPath` (currently root-mode runc), Bun creates the instance's cgroup directory itself and programs the eBPF maps against its inode *before* the workload starts (create → program → start). There is no window in which the process runs ahead of its policy. A node without this runtime contract refuses the workload; ProcessGrill, Apple Container, non-eBPF builds and rootless runc don't quietly fall back to post-start programming.
3. Exact destinations go into per-family hash maps (`egress_map`, `egress6_map`); CIDRs into per-family LPM tries with the ports of enclosing prefixes folded into more specific entries.
4. Enforcement requires four live hooks: `connect4` and `connect6` cover connected TCP/UDP sockets, while `sendmsg4` and `sendmsg6` cover unconnected UDP (`sendto()` doesn't invoke a connect hook). If any hook is unavailable, deploys with an allowlist are refused.
5. Bun re-resolves DNS-based entries periodically (about every 5 minutes) and reprograms the maps when a hostname's addresses change.
6. Bun reports the four hooks and pre-start runtime support as a typed live node capability. The scheduler filters policy-bearing workloads using it, and the agent repeats the check immediately before start so a stale report can't open a gap.
7. Every one-second agent tick verifies the live hooks and each protected cgroup's enforcement flag. It repairs a missing flag once and verifies the result. Hook loss, an unreadable map or failed repair stops the affected workload, records the affected app and makes the node unready until all four hooks recover. The slower kernel-truth sweep (`[ebpf] sweep_interval_secs`, default 60) still scrubs stale state and rebuilds all entries.
8. `allow_franchise` remains unimplemented. Bun refuses it explicitly rather than starting a workload with unrestricted cross-cluster egress.
9. Every allowlist implicitly permits the node's DNS responder (the address Bun installs in workloads' `resolv.conf`) on port 53, so a workload can resolve the hostnames on its list and `.internal` names. Without `[dns]` there is no responder, and the allowlist must name its resolver.

### 5.10 Image Signing Trust Roots

`[images.trust_policy] require_signatures` admits a Pickle-hosted image only
when its attached signature verifies under one of two trust roots:

- **The cluster root CA** (keyless). The per-namespace build signer
  (`spiffe://…/job/build-signer`, a code-signing leaf from the Workload CA)
  signs what `relish build` pushes. No configuration: the chain, validity,
  code-signing EKU, SPIFFE identity and CRL are all checked against state the
  council already holds.
- **Operator keys** (`trust_policy.keys`). Base64 uncompressed ECDSA P-256
  public keys in each node's config file. `relish sign IMAGE --key PATH`
  resolves IMAGE to its manifest digest, signs the digest locally, and sends
  `{digest, public_key, signature}` to `POST /v1/identity/sign` (unscoped
  Admin). The agent checks only that the signature verifies under the key it
  carries, then writes `AttachSignature`; trust is decided at deploy time.
  `relish sign keygen --out PATH` makes a PKCS#8 PEM key (mode 0600, never
  overwrites) and prints the public key line; any unencrypted PKCS#8 P-256
  key from `openssl genpkey` works too.

Why the operator holds the external key rather than the cluster: if the
cluster held a signing key behind `/v1/identity/sign`, any Admin API token
could make any image trusted. With the key on the operator's machine and the
public half in node config, making an image trusted takes the private key and
write access to node config; a stolen API token can only attach signatures
nobody trusts. (The first `relish sign` signed with a key the agent generated
per call and discarded, so no policy could ever list it; that path is gone.)

The manifest carries a single signature slot, so a later `relish sign`
replaces an earlier signature (including a build signer's). Signatures bind
digests, never tags: re-pushing a tag leaves the new digest unsigned.

The signature format is Pickle's own (P-256 over the digest string), not
cosign's. Images from outside Pickle carry no signature Pickle checks yet,
but every apply binds their tags to digests (`nginx:1.27@sha256:…`), so the
bytes that run are the bytes the apply resolved (F03 U1, #361). Which
upstream registries a node runs images from is a third trust root,
`[[images.trust_policy.upstream]]` (`match` a repository or a `*` prefix; the
most specific rule wins) with `[images.trust_policy.upstream_default] allow`
(default `true`; `false` makes the rules an allow-list). The node handling an
apply checks it before contacting any registry, and Bun checks it again before
every deploy where a council catalogue tells Pickle's images from upstream
ones (F03 U2). It stays in `node.toml` for the same reason the keys do:
nothing an API token can change should decide what the cluster trusts. A rule
with `require_signatures = true` and `cosign_keys` (PEM P-256 keys) makes Bun
verify a key-based cosign signature over the bound digest before every
deploy, off the agent loop, reading the `.sig` image through the pull-through
cache when it's on (F03 U3). Either half without the other is refused at
startup.

---

### 5.11 Audit Log

**Shipped (#685).** Audit records used to live only in the 1024-entry event ring (`bun::events::EventStore`), next to health, deploy and job events. A busy array evicted them within seconds, a restart emptied the ring, and only five areas (tokens, CAs, secrets, namespace keys, faults) recorded anything. Each node now keeps its own store, `bun::audit::AuditLog`:

- **Format and place.** JSON Lines under `{[storage] data}/audit/`, in segments named `audit-<first sequence>.jsonl`. A record (`AuditRecord`) has a per-node `sequence` that keeps counting across restarts, `timestamp`, `kind`, `severity`, `action`, `principal`, `app`, `namespace`, `node`, `source_address`, `details` and `message`.
- **Durability.** One dedicated writer thread owns the files, fed by a bounded `mpsc` queue, so no Tokio worker blocks on disk. It appends and `sync_data`s each record and replies on a oneshot; the API waits for that (at most `AUDIT_WRITE_TIMEOUT`, 5 s) before answering. Audit traffic is a few records a second, so one sync per record is cheap. On open, a half-written last line is ended with a newline and skipped on read.
- **Bound.** `[storage] audit_max_bytes` (64 MiB default, 64 KiB minimum) is shared by eight segments. A record that would push the newest segment past its share starts a new one; when the total passes the bound the oldest segment is deleted, never the newest.
- **Failure.** A failed write (or a full queue) is printed to stderr and counted (`AuditLog::failures`); the action still happens. `GET /v1/audit` reports the count as a warning.
- **No secrets.** Handlers never put one in a record; as a backstop the writer runs every `message` and `details` value through the shared redaction rules in `crate::redact` (#1083): `rbrg_…` tokens become `rbrg_[redacted]`, `ENC[AGE:…]` values `ENC[AGE:[redacted]]`, age identities `AGE-SECRET-KEY-1[redacted]`, PEM private-key blocks lose their body, and URL user information becomes `scheme://[redacted]@host`. The same module cleans the text `relish agent` wraps in `untrusted` objects.
- **Coverage.** One route layer (`bun::api::audit::audit_layer`, inside the auth layer) records every route in `AUDITED_ROUTES` that answers 2xx, with the caller's principal, the address from `ConnectInfo`, and `{app}`/`{namespace}` from the path. Handlers that know more add it through `bun::audit::annotate` (a manifest's namespace and workloads, a decommission's target, an upgrade's version), carried in a task-local for the request. Token, CA, secret and fault handlers record their own, richer events; the agent records `fault.expired` and the token sweep and namespace-key loops record as `system`. A test (`every_mutating_route_is_audited_or_exempt`) makes every `POST`/`DELETE` route in the authorisation matrix choose: layer-audited, self-audited or exempt with a reason (node-to-node plumbing, heartbeats, reads).
- **Read.** `GET /v1/audit?since&until&action&principal&namespace&limit` (newest `limit`, default 100, at most 10,000, oldest first) needs an unscoped Admin with the cluster-wide `admin` permission, and refuses the service principal. `?cluster=true` asks every live member under the caller's own credential (not the service token), so each repeats the check, and merges by `(timestamp, node, sequence)` with a warning per member that didn't answer. `relish audit` wraps it.
- **Ring.** `EventStore::record_audit` still puts each record in the ring and the live stream, so the TUI and `relish events` show it as it happens.
- **Refusals (#798).** A 401 or 403 on any layer-audited or self-audited route is recorded as `api.refused` (kind `refusal`, severity warning). The recorder, `bun::api::audit::refusal_layer`, is a second route layer *outside* the auth layer, because a request without a valid credential is answered by `auth_middleware` and never reaches `audit_layer`. For a refusal that does get that far (a role, `[permission]` or scope check in the handler), `audit_layer` attaches the caller's principal and whatever the handler annotated (a manifest's namespace) to the response as a private extension, and `refusal_layer` takes it off. The `reason` detail is `unauthenticated` (401), `scope` (403 built by `sesame::auth::scope_refusal`, which marks the response with `RefusalReason::Scope`) or `forbidden` (any other 403). The record also has `route` (`POST /v1/apply`), `attempted` (the action a success would have recorded), `token_name` when authenticated, the source address and the path's app and namespace; never the credential or the body. `principal` is `anonymous` without a valid credential.
- **Refusal rate limit.** Refusals are free for the caller, so `bun::audit::refusals::RefusalLimiter` keeps a fixed 60 s window per (source IP, principal): the first 5 refusals are recorded, the rest counted. A window that closes with suppressed refusals produces one `api.refusals_suppressed` record (`suppressed`, `source`, `window_start`, `window_seconds`), written by the next refusal or by a 15 s sweeper task, whichever comes first. All sources together are capped at 100 records a window, and the limiter tracks at most 256 sources; refusals from further sources while it's full are counted under one overflow source (`*`, "other sources"). So a flood writes at most about 100 refusal records plus one summary per tracked source a minute, a few hundred KiB an hour, which can't push real records out of a 64 MiB log. The constants are fixed, not configurable.
- **Disk pressure (#798).** The audit directory counts toward task-data pressure (`disk_pressure::node_data_bytes`) alongside `{data}/task-arrays`, since both share the data filesystem.

- **Forwarded calls (#3143).** A call a follower forwards to the leader is recorded once, by the leader. The follower's forward carries `x-reliaburger-forwarded` and, in `x-reliaburger-forwarded-client`, the address of the client it's serving (`apply::mark_leader_forwarded`). The leader's `audit_layer` believes both only when the request came over TLS with a client certificate naming a node (`proven_forwarder`): the handshake checked it against the Node CAs and `refuse_stale_tls_peer` refused a retired node. Then the record keeps the caller's own principal and `token_name` (the forward carries the caller's credential), takes the client's address as `source_address`, and adds `forwarded_from` (the follower) and `forwarded_to` (the leader). Once that record is synced, the leader answers with `x-reliaburger-audited-by: <leader>`. The relay that copies the leader's answer back turns it into a private `AuditedByLeader` response extension (`apply::carry_leader_audit`), and a follower whose answer carries it records nothing, if its `ClusterHttp` is mTLS (a plaintext follower ignores it). The leader's layer strips any `x-reliaburger-audited-by` a handler's answer already carries before it adds its own, and confirms only layer-audited routes. Since each node keeps its own log, a forwarded call's record lives only on the node that led at the time, and its `source_address` and `forwarded_from` are the forwarding node's assertion; the principal and `token_name` come from the token the leader checked. Neither side trusts a client: without a node certificate the forwarding headers change nothing and the leader sends no confirmation, and the follower reads the confirmation only on the leader's answer. A leader that couldn't write its record, or has no log, sends none, so the follower records the call as before. In a plaintext development cluster nothing proves which node forwarded a call, so both nodes record it, the leader with the follower's address. Refusals are unchanged: a refusal the leader answers is recorded where `refusal_layer` sees it, on both nodes.

**Planned:** central retention (shipping records off the node, so a decommissioned node's history survives it) and tamper evidence (hash-chained records).

### 5.12 Master-Key and Service-Token Rotation (plan, #709)

> **Status: planned, not built.** Nothing rotates the cluster master key or
> the service token today. A node that leaked the master key leaves the
> cluster compromised for good, and the response is a rebuild (§7.7). This
> section is the plan [#1654](https://github.com/reliaburger/reliaburger/issues/1654) implements.

**What the master key keys.** One 32-byte key, `master.key` on every node, is
the input to:

| Use | Derivation | Where |
|---|---|---|
| The service token, the cluster's own bearer for node-to-node API calls | HKDF with a fixed salt (`SERVICE_TOKEN_SALT`), so it never changes | `sesame::token::derive_service_token` |
| Gossip HMAC, which every datagram carries | HKDF | `sesame::mtls::gossip_hmac::derive_gossip_key` |
| Raft log entries at rest | HKDF with a fresh salt per entry (§5.6) | `council::log_store` |
| Every wrapped key in council state: the age keypairs, the intermediate CA keys, the OIDC signing key, namespace keys, GitOps credentials | HKDF per key (`sesame::crypto::wrap_key`) | `sesame::ca`, `sesame::secret`, `sesame::oidc`, `lettuce::types` |

So a rotation has to change all four without a moment where nodes on the old
key and nodes on the new key can't talk, and without losing a wrapped key or
a log entry it can no longer open.

**Shape: a versioned key with an epoch.** The master key becomes a set
`{epoch → key}` with one *active* epoch and at most one *previous*. Every
derived artefact records the epoch it was made under:
- gossip datagrams carry the epoch beside the HMAC tag;
- an encrypted log entry's envelope records it next to its salt;
- a `WrappedKey` records it in its header.

A reader looks the key up by epoch; a writer always uses the active one. The
epoch only grows, and it's committed through Raft, so every node agrees which
key is active.

**The steps, each a Raft entry the leader proposes:**

1. **Prepare.** An unscoped Admin runs `relish secret rotate-master-key`
   (leader only, audited, never the service principal). The leader generates
   the new key, and `MasterKeyPrepare { epoch }` commits that it exists. The
   key itself never goes into Raft: the log is keyed by it.
2. **Distribute.** Each node fetches the new key from the leader over mTLS,
   the way an appliance node already fetches the master key at enrolment
   (`GET /v1/cluster/master-key`, G1), and writes it beside the old one,
   `0600`, before acknowledging. The leader waits for every live node's
   acknowledgement (or an operator's `--force` naming the nodes it gives up
   on, which then can't rejoin without a new enrolment).
3. **Dual acceptance.** Once every node holds both keys, `MasterKeyActivate
   { epoch }` makes the new epoch active. From then on, nodes sign gossip,
   derive the service token and write log entries under the new key, and
   still accept the previous epoch. The service token is then derived per
   epoch, and both tokens authenticate until the next step.
4. **Re-wrap.** The leader unwraps every `WrappedKey` in council state under
   its old epoch and proposes the same keys wrapped under the new one, in
   one entry, refused if any key changed since the leader read it (the
   pattern `RotateSecretKey` already uses for namespace keys, §5.5).
5. **Re-key the log.** Entries before activation stay under the old key until
   a snapshot covers them, and a snapshot purges them. So the old key stays
   needed until the first snapshot after activation, which the leader forces
   (`trigger().snapshot()`) once the re-wrap commits.
6. **Retire.** `MasterKeyRetire { epoch }` drops the previous epoch. Nodes
   delete the old key file, stop accepting old-epoch gossip and the old
   service token, and refuse any log entry or wrapped key still under it,
   which by then nothing should be.

**Failure and abort cases.**
- **A node is down during distribute.** The rotation waits. `relish secret
  rotate-master-key --abort` before activation deletes the new key everywhere
  it reached, so nothing changed.
- **The leader fails mid-rotation.** Every step is a committed entry, so the
  new leader reads where the rotation stands and carries on. The new key is
  on every node that acknowledged, so it doesn't need the old leader.
- **A node misses activation.** It still accepts the previous epoch, so its
  gossip keeps verifying until retire. A node that misses retire is refused
  by everyone else's gossip from then on, and rejoins through enrolment.
- **Abort after activation.** Not supported. It would mean activating the old
  key again, which is just a second rotation.

**What F03b changes.** The master key is the whole cluster's secret because
every node holds it. Worker key separation (F03b on the roadmap) keeps the
CA, age and OIDC keys on council nodes only, and gives each worker its own
key for the log it doesn't keep and the gossip it does sign. A worker leak
then rotates one worker's key, and only a council leak needs this whole
procedure. The epoch scheme above is the same either way, so F03b doesn't
have to wait for it, or it for F03b.

**Tests the implementation starts from:** a gossip datagram signed under the
previous epoch verifies until retire and is dropped after; a log entry
written before activation reads back after it; the re-wrap entry is refused
if a wrapped key changed underneath it; and a gated cluster test rotates the
key on three nodes while writes and gossip keep flowing.

## 6. Configuration

Security settings are node config: the `[security]` section of each node's `node.toml`, which `relish init` and `relish join` write. Several blocks below are design sketches that Bun doesn't parse; each says so, and `node.toml` refuses unknown keys, so copying one in stops Bun at start-up.

### 6.1 Certificate Lifetimes and Rotation

```toml
[security]
# Workload certificate lifetime. Default: 1 hour.
workload_cert_lifetime = "1h"

# Workload certificate rotation interval (should be < lifetime).
# Default: 30 minutes (half of lifetime).
workload_cert_rotation = "30m"

# Grace period extension when council is unreachable.
# Bun continues using an expired workload cert for up to this duration.
# Default: 4 hours.
cert_grace_period = "4h"

# Node certificate lifetime. Default: 1 year.
node_cert_lifetime = "365d"

# Ingress certificate lifetime. Default: 90 days.
ingress_cert_lifetime = "90d"

# Intermediate CA lifetime. Default: 5 years.
intermediate_ca_lifetime = "5y"

# CA key algorithm. Options: "ecdsa-p256", "ecdsa-p384", "ed25519", "rsa-4096".
# Default: "ecdsa-p256".
ca_algorithm = "ecdsa-p256"
```

The block above is the design sketch. What ships in 0.1.0 is narrower: the
lifetimes are compiled constants in `src/sesame/ca.rs` (`NODE_LEAF_LIFETIME`
one year, `INGRESS_LEAF_LIFETIME` 90 days, workload identity one hour in
`src/sesame/identity.rs`, root CA 10 years, intermediates 5 years), and the
only node-config knob is a development-only override for the two leaf classes.

#### 6.1.1 Soak override: `leaf_lifetime_override_secs`

```toml
[testing]
safety_class = "development"

[security]
leaf_lifetime_override_secs = 3600
```

**Why it exists.** A node leaf renews at six months, so a 24-hour soak would
exercise node renewal zero times. Qualifying renewal under restarts, leader
changes and power cuts needs dozens of renewals per node per day. The override
shortens the node leaf and the cluster-issued ingress leaf to the given number
of seconds; at 3600 a node renews roughly every 27 minutes (half of the
3,900-second signed window, which includes the 300-second backdate).

**Why development only.** A short leaf turns every leader outage longer than
half the lifetime into a fleet-wide expiry, which then needs operator
re-enrolment. That's the right trade in a soak and the wrong one anywhere else,
so `NodeConfig::validate` refuses the key unless `[testing] safety_class` is
`development` (an absent section is `unknown`, which is refused). The value
must be between 600 seconds (`MIN_LEAF_LIFETIME_OVERRIDE`) and 90 days: it
shortens both leaf classes, so it can't exceed the shorter default without
lengthening ingress leaves. Workload identity and the CA lifetimes aren't
affected. Bun refuses to start on a violation, naming the key.

**Where it takes effect.** The lifetime is decided where the leaf is signed:

| Leaf | Signed by | Whose value applies |
|------|-----------|---------------------|
| Node leaf, renewal | council leader (`POST /v1/cluster/renew`, `issue_renewal`) | the leader's |
| Node leaf, join | the member handling the join (`handle_join_issue`) | that member's |
| Node leaf, `relish init` | `relish` on the operator's machine | always one year |
| Ingress leaf | each ingress node for itself (`IngressCertResolver`) | that node's |

**When nodes disagree.** The issuer's value always sets the signed lifetime;
operators should give every node the same value. The renewal worker also treats
its own override as a ceiling (`NodeRenewalWorker::with_leaf_lifetime_ceiling`):
it renews no later than the midpoint of a ceiling-length leaf (for 3600,
1,650 seconds after issue), whatever the signed lifetime. That covers the two
awkward cases:

- A node that gains the override while holding a one-year leaf (including the
  first node's `relish init` leaf) renews within half the override instead of
  in six months, and gets a short leaf from a leader that also carries it.
- A node with the override behind a leader without it gets a one-year leaf
  back. It renews again half a ceiling later, not on the next one-second tick,
  so a mismatch costs one extra renewal per half-override and never a loop.

A node without the override behind a leader with it simply receives short
leaves and renews at their midpoint as usual.

### 6.2 Node Authentication

> **Planned, not parsed: Bun refuses these keys.** `[cluster]` has no
> `node_attestation`, `join_token_ttl` or `external_ca_path`, and TPM and
> external-CA attestation don't exist. A join token's lifetime is the `--ttl`
> flag of `relish join-token create` (default 15 minutes, 1 second to 1 hour;
> a token minted into a seed may last up to a week).

```toml
[cluster]
# Node attestation mode during join.
# Options: "none" (default), "tpm", "certificate".
node_attestation = "none"

# Join token TTL. Default: 15 minutes.
join_token_ttl = "15m"

# External CA certificate for "certificate" attestation mode.
# Path to a PEM file containing the trusted external CA.
external_ca_path = ""
```

### 6.3 API Tokens

```toml
[security.tokens]
# Default lifetime of new Deployer and ReadOnly tokens: "<n>d", "<n>h" or
# "none". Admin tokens never get one. Default: "90d".
default_ttl = "90d"
```

Only `default_ttl` is parsed. The rotation grace is per call
(`relish token rotate --grace-hours`, 24 by default) rather than a node
setting, and per-token rate limiting is not part of F05.

### 6.4 Secret Encryption

```toml
# Every namespace has its own secret key (F05 I4, #3409); there's no setting.
# Declaring the namespace, even with nothing in it, creates the key in the
# same Raft entry (§5.5). Its values decrypt only with its own key.
[namespace.team-payments]
```

### 6.5 Network Security

```toml
[cluster]
# Planned, not currently parsed or enforced: default policy for apps without
# an [egress] block.
# Options: "deny" (default, recommended), "allow" (escape hatch for migration).
default_egress = "deny"
```

```toml
[security]
# Operator networks allowed through the perimeter to this node's API port
# (`bun --listen`, default 9117) and to no other port. Implemented.
operator_cidrs = ["10.0.0.0/8", "192.168.1.0/24", "2001:db8:1::/48"]
```

`operator_cidrs` sits in `[security]` beside `bootstrap_peers`, the other
perimeter allowlist, and is node-local (it is not replicated through Raft or
gossip). The two lists differ on purpose: a bootstrap peer is a future cluster
member and may reach the API and the gossip, Raft and reporting ports; an
operator network reaches the API port only, because no human client speaks the
cluster protocols. The Pickle registry port is not in the perimeter's drop set
(it relies on its own TLS and authentication), so the list does not mention it.

Validation happens at config load (`NodeConfig::validate`), so Bun refuses to
start rather than silently keeping the operator locked out. Entries are IPv4 or
IPv6 CIDRs, or bare addresses (a single host). A `/0` in either family is
refused with no override: opening the API to every address is never what the
setting is for. A CIDR with host bits set (`192.168.0.17/24`) is refused with
the intended network in the error. Only the parsed, re-serialised form reaches
`nft -f`. The default is empty, which renders no operator rule at all, so the
laptop quickstart (whose API forward arrives on the node's loopback) is
unaffected. Token and mTLS authentication on the API are unchanged; this is a
packet-filter setting only. The list is read at startup; changing it means
restarting Bun.

The perimeter closes the host ports Bun has published, not the whole
`[network] port_range` (#2537). The input chain drops `tcp dport @published`,
an `inet_service` set in each family's `reliaburger_fw` table that follows the
port allocator (`firewall::published::PublishedPorts`). Ordering is the
contract: a port joins the set before its workload is created
(`create_with_secrets` covers it with `add element`), and leaves it only when a
rebuild of the whole table renders the allocator after the port was released.
One lock, held across each write and the allocator read inside it, makes the
writes land in the order they were decided, so a rebuild can never drop a port
a cover added after its read. A cover waits for the process's first rebuild:
after a crash, adoption reserves the surviving workloads' ports before the
loop starts, the first tick's rebuild renders exactly those (plus anything
allocated since), and nothing new is published until it has landed. A cover
that can't complete fails the launch rather than publish an unprotected port,
so a node whose perimeter never loads (`nft` missing, a rule the kernel
rejects) fails every launch with an in-range host port after 30 s
(`FirewallError::NotInPlace`); before #2537 it ran them with a warning. The
tick rebuilds whenever `PublishedPorts`' view of the kernel's set differs from
the allocator's ports, which catches a port a failed launch covered and then
released. A failed rebuild clears that view and asks for another, since an
`nft` killed on its timeout may have committed. A host app awaiting its
startup retirement takes no allocator claim (#2601), so its port is kept in
the set as a lingering port until the retirement confirms the exit.
Only allocator ports inside the range join the set, so the set never closes a
port the old range drop left open: a host app's own `port` outside the range
(8080, say) answers outsiders as it did before.
Ports published to containers are also held on the forward hook after the
port map's rewrite, which matches `ct status dnat` rather than a port.

```toml
# Per-app egress allowlist.
[app.api.egress]
allow = [
    "*.amazonaws.com:443",
    "api.stripe.com:443",
    "db.example.com:5432",
]

# Per-app inbound firewall (eBPF layer).
# Each entry is a string: a bare "app" (same namespace as the target) or
# "namespace/app" for a cross-namespace source. (The AppRef struct in §4.7 is
# the internal representation; the config format is these strings.)
[app.payment-service.firewall]
allow_from = ["api", "admin", "team-web/frontend"]
```

### 6.6 OIDC Configuration

> **Planned, not parsed.** `[security]` has no `oidc` table, so Bun refuses
> `issuer` as it refuses the per-app audiences below; the issuer is derived
> from the cluster's API endpoint.

```toml
# PLANNED, not parsed: Bun refuses the whole block.
[security.oidc]
# The OIDC issuer URL published in the discovery document.
# Default: derived from the cluster's API endpoint.
issuer = "https://reliaburger.prod.example.com"

# Per-app audience configuration.
# PLANNED — not yet emitted into JWTs. Minted tokens currently carry only
# aud = ["spiffe://<cluster>"]; these extra audiences are not appended (§5.3).
[app.api.identity]
audiences = ["sts.amazonaws.com"]

[app.data-pipeline.identity]
audiences = ["sts.amazonaws.com", "iam.googleapis.com"]
```

### 6.7 Council Size

```toml
[cluster]
# Number of council (control plane) nodes.
# Must be odd for Raft quorum. Affects CA key replication.
council_size = 3
```

---

## 7. Failure Modes

### 7.1 Council Outage (Workload Certificate Expiry)

**Scenario:** All council nodes are unavailable. No CSRs can be signed.

**Impact:**

- Running workloads continue operating with their current certificates.
- Bun rotates each workload certificate at half its one-hour lifetime. While the council is down, each attempt fails and Bun keeps the certificate it has, trying again until it expires.
- Total window before mTLS breaks: one hour from each instance's last successful rotation, so between 30 and 60 minutes after the outage starts. After that the certificate has expired and peers that verify it refuse it.
- A certificate that expires during the outage stays expired until a leader signs again; Bun retries its CSR every rotation tick and installs the new certificate as soon as one comes back, with no restart (#2533).
- New workloads that start during the outage cannot receive identity certificates. They wait for council availability.

> **Grace period: planned, not implemented.** The design extends an expired certificate locally by up to 4 hours, for a 5-hour window, flags it in the event log, warns in `relish wtf` and fires an alert (§5.3 step 7). None of that runs.

**Mitigation:** Council size of 3 or 5 ensures quorum survives single-node or dual-node failures. Plan council maintenance in windows shorter than 30 minutes, or accept that workload mTLS stops until the council is back.

### 7.2 CA Key Compromise

**Scenario:** An intermediate CA private key is exfiltrated from a council node.

**Impact:**

- **Node CA compromised:** Attacker can forge node certificates and join the cluster as a fake node.
- **Workload CA compromised:** Attacker can forge workload identity certificates and impersonate any app.
- **Ingress CA compromised:** Attacker can forge ingress TLS certificates.
- Compromise of one intermediate CA does not affect the others. A leaked Workload CA key cannot forge node certificates.

**Response:**

1. Immediately run `relish ca rotate --role ROLE --root-backup FILE` for the compromised intermediate CA (§5.8). Root rotation is planned ([#362](https://github.com/reliaburger/reliaburger/issues/362)).
2. Retiring the old intermediate is what stops its certificates: once its `Retiring` window ends, verifiers no longer trust it (§5.8). Revoking every certificate it issued, by serial, is planned ([#362](https://github.com/reliaburger/reliaburger/issues/362)). A node you believe holds the key is expelled with `relish decommission-node` (§5.7).
3. The dual-signing period ensures existing legitimate certificates continue working during the transition.
4. Investigate how the key was exfiltrated. Council nodes should have restricted access. At-rest encryption covers Raft log entries only, under the master key on the same host (§5.6); TPM sealing is planned hardening, not yet active.

**Root CA compromise:** If the sealed root CA backup is stolen, the attacker can sign new intermediate CAs. This requires a full PKI re-bootstrap: `relish init` on a new cluster and migrating workloads.

### 7.3 Join Token Leak

**Scenario:** A join token is accidentally exposed (e.g., CI logs, terminal recording), or captured on the wire by a host that answers `relish join`'s first, unverified request with its own CA.

**Impact:** An attacker with the token can join a rogue node to the cluster within the token's TTL (default 15 minutes).

**Mitigations:**

- Tokens are single-use: once consumed, a second use is rejected.
- Tokens are short-lived: default 15 minutes.
- Tokens are output to stderr only, never written to disk or structured logs.
- Each token enrols exactly one node id, the one it was created for.
- `relish join` requires `--ca-fingerprint` (#2410). It fetches the cluster CA over a connection that can't verify anything yet, so without the pin a host on the path could offer its own CA, receive the token over a connection that CA vouches for, and spend it against the real cluster within its TTL. With the pin, a different root is refused before the token is sent. `--insecure-trust-first-ca` opts out by name and prints the offered fingerprint as a warning, still before the token is sent. The appliance seed and the quickstart scripts always pin.
- TPM attestation, where the token alone wouldn't be enough, is planned.
- If a leak is suspected before the token is consumed: `relish join-token revoke <node-id>` revokes every unused token for that node id. Once the TTL has passed, the token is useless anyway.
- If a rogue node has already joined: `relish decommission-node <rogue-node> --workloads-stopped --reason "..."` retires its id, and every node refuses its certificate within five seconds (§5.7). Revoking its certificate by serial with `relish ca revoke` is planned (#362).

### 7.4 CRL Propagation Delay

**Scenario:** A node is retired with `relish decommission-node` (or, once #362 lands, a certificate is revoked), but some nodes have not yet picked up the change.

**Impact:** The retired node can still communicate with nodes that hold the old state. Each node refreshes the CRL and the retired-node list from its Raft replica every five seconds, so the window is one refresh interval after the entry reaches that node's replica.

**Mitigations:**

- A long-lived Raft connection is re-checked before each use, not only at its handshake (#928).
- Nodes that are temporarily unreachable (and thus miss the update) pick it up from Raft when they reconnect and catch up.
- A `relish ca revoke` that reports which nodes have acknowledged the new CRL is planned (#362).

### 7.5 Raft Log Encryption Key Loss

> **Applies only once TPM sealing ships.** Today the log key comes from the
> cluster master key, which every node holds, so moving a disk to new hardware
> doesn't break decryption. This failure mode is about the planned design.

**Scenario:** A council node's disk is moved to different hardware, breaking TPM sealing.

**Impact:** The Raft log cannot be decrypted on the new hardware. The node cannot start.

**Mitigation:** The node must re-join the cluster as a new council member. Raft replication will provide the current state from the other council nodes. The node derives a new encryption key from its new identity. This is by design -- TPM sealing prevents offline disk access.

### 7.6 Age Private Key Loss

**Scenario:** All council nodes are permanently lost, and the age private key was not backed up separately.

**Impact:** All `ENC[AGE:...]` secrets in git become unrecoverable.

**Mitigation:** The age private key is replicated across all council nodes via Raft. Losing all council nodes simultaneously is a catastrophic scenario that also loses all other cluster state. `relish init --import-key` allows bootstrapping a new cluster with a previously exported private key. Operators should maintain offline backups of the age private key for disaster recovery.

### 7.7 Master Key Compromise

**Scenario:** The cluster master key (`master.key`) has left a node: a stolen disk, a copied backup of the node, or root on any node.

**Impact:** Everything §5.12 lists. The holder can sign gossip that every node accepts, call node APIs with the service token, read the Raft log at rest, and unwrap the age keys, the intermediate CA keys and the OIDC signing key from council state.

**Response:** Rebuild the cluster. Neither the master key nor the service token can be rotated yet (§5.12), and rotating the keys that can be rotated doesn't help while the master key unwraps their replacements.
1. Create a new cluster: `relish init` on fresh or reinstalled machines, or `relish machines claim --create` for appliances. It gets a new master key, CA, age key and OIDC key.
2. Seal every secret again for the new cluster: `relish secret pubkey --namespace X` gives each namespace's age public key for `relish secret encrypt`. Values sealed to the old cluster's key are readable by whoever holds the old master key.
3. Apply your configs to the new cluster and move traffic to it.
4. Shut down every node of the old cluster and wipe its disks. A node left running still accepts the leaked key.

---

## 8. Security Considerations

### 8.1 Threat Model

The threat model assumes:

- **Trusted:** The operator who runs `relish init` and has access to the sealed root CA backup.
- **Semi-trusted:** Council nodes. They hold sensitive key material. The intended hardening (minimal attack surface, TPM sealing, encrypted Raft state) is only partly shipped: Raft log entries are encrypted under the master key, the snapshot is plaintext, and TPM sealing is planned (§5.6). For keys in the snapshot, the protection is the per-key HKDF wrapping.
- **Untrusted:** Worker nodes. They may be compromised. The system is designed so that a compromised worker node has limited blast radius.
- **Untrusted:** Network between nodes. All inter-node communication is mTLS-authenticated and encrypted.
- **Untrusted:** External network. Declared app allowlists are default-deny; apps without an egress block remain unrestricted until the planned cluster default lands. nftables perimeter rules and Wrapper-only ingress cover inbound traffic.

### 8.2 Compromised Worker Node

> **Current blast radius is larger than the target model.** Because every
> clustered node loads the cluster master key and bootstrap security state
> (§3.2), a compromised clustered node can locally unwrap the age private key,
> the intermediate CA private keys and the OIDC signing key. The mitigations
> below describe the *intended* worker/council split, which is planned work; a
> node compromise today should be treated closer to a council compromise (§8.3)
> until the key split ships.

**What the attacker gains (today):**

- The node's own node certificate and private key (can impersonate this specific node).
- Workload certificates for workloads currently running on this node (1-hour lifetime).
- Plaintext secret values for workloads running on this node (in-memory only, not on disk).
- The ability to send CSRs for workloads scheduled on this node.
- The cluster master key and bootstrap state, and therefore the ability to unwrap the age private key, the CA private keys and the OIDC signing key.

**What the target model intends the attacker cannot do (not all enforced today):**

- Obtain certificates for workloads on other nodes (CSR validation checks Meat's scheduling state — this *is* enforced).
- Forge certificates for arbitrary workloads — **not yet guaranteed:** CA private keys are currently derivable on every node.
- Decrypt secrets for other namespaces — **not yet guaranteed:** every namespace has its own age key (§5.5), but every node can still unwrap every namespace's key until the master key is split (F03b).
- Access the age private key, CA private keys, or OIDC signing key — **not yet guaranteed** (see the note above).
- Modify the Raft log or cluster state through Raft (requires council consensus — this *is* enforced: the Raft listener serves only RPCs that a council voter sends under its own certificate, so a compromised non-member node can neither append entries, collect votes nor move the recovery epoch fence over Raft; see the transport contract in §5.1 and `council::admission`). It still holds the master key and the bootstrap state, so this doesn't stop it reading or decrypting what those protect, and a fresh node joining the council trusts the first node that replicates to it.
- Bypass nftables perimeter rules on other nodes.

**Response:**

1. Stop or fence the node, then `relish decommission-node <compromised-node> --workloads-stopped --reason "..."`: every node refuses its certificates within five seconds (§5.7). Revoking them by serial with `relish ca revoke` is planned (#362). Because a node can unwrap the CA keys today (see the note above), also rotate the intermediates with `relish ca rotate` (§5.8).
2. Workload certificates for that node expire within 1 hour (or sooner if council stops renewing them).
3. Rotate any secrets that were exposed to workloads on that node.

### 8.3 Compromised Council Node

**What the attacker gains:**

- All intermediate CA private keys (can forge any certificate).
- The age private key (can decrypt all secrets).
- The OIDC signing key (can forge JWTs).
- The Raft log contents (all cluster state).

**What the attacker cannot do:**

- Forge the root CA, unless this is the node `relish init` ran on. That node keeps the root key sealed beside `master.key`, so its root can recover it (#709 makes the root truly offline). On any other node the root key isn't there.
- Act unilaterally if other council nodes are not compromised (Raft requires quorum for writes).
- However, read-only access to the key material is sufficient for forging certificates and decrypting secrets.

**Response:**

1. Isolate the compromised council node immediately.
2. Rotate all intermediate CAs: `relish ca rotate --role ROLE --root-backup FILE` for each role (§5.8).
3. Rotate the age keypair: `relish secret rotate`.
4. Rotate the workload signing key: `relish identity rotate-signing-key` (§5.7a). The old key keeps verifying for its 4,500 s window, so tokens the attacker minted before you rotate stay valid until it ends. The master key and the service token can't be rotated yet: there's no command for either ([#709](https://github.com/reliaburger/reliaburger/issues/709), §5.12). The node held both, so the attacker can sign gossip and call node APIs as the cluster for as long as the cluster lives. **Rebuild the cluster** (§7.7) rather than trusting rotations of the keys that can be rotated.
5. If you must keep the cluster running while you rebuild, rotate what you can now: every API token except the service token (`relish token`), the intermediate CAs, the age keypair and the workload signing key (steps 2 to 4).
6. Audit all cluster activity during the compromise window: `relish audit --cluster --since <start> --until <end>` lists every node's records, with the principal and source address of each action (§5.11). Read the compromised node's log before you rebuild it; there is no central copy yet.
7. Investigate the attack vector and harden council node access.

**Prevention:**

- Council nodes should have the smallest possible attack surface.
- TPM sealing would ensure key material cannot be extracted even with disk access (planned — not implemented).
- Encrypted Raft log entries protect against offline access to a copied log, but the key is the master key on the same host and `snapshot.redb` is plaintext (§5.6). Per-key HKDF wrapping protects the age/CA keys stored in Raft state.
- Council nodes should be on a restricted management network.

### 8.4 Join Token Theft

See Section 7.3. The short TTL (15 minutes), single-use property, and optional TPM attestation limit the blast radius. The token is the only shared-secret moment in the entire cluster lifecycle.

### 8.5 DNS Poisoning of Egress Allowlists

**Scenario:** An attacker poisons DNS responses for a hostname in an app's egress allowlist, causing Bun to add a malicious IP to the eBPF maps.

**Impact:** The app could connect to an attacker-controlled server instead of the legitimate service.

**Mitigations:**

- What ships: Bun resolves each hostname entry with one lookup through the node's own resolver, re-resolves it periodically, and rewrites the kernel maps when the answer changes. It compares no answers and logs no audit event for the change.
- *(Planned)* Resolve through several upstream servers, require consistent answers, and log divergent ones as security events.
- *(Planned)* Log a changed answer for audit.
- IP-based allowlists (CIDR notation) are immune to DNS poisoning.
- DNSSEC validation can be enabled in the system resolver to cryptographically verify DNS responses.
- For highly sensitive services, use IP-based allowlists instead of hostname-based ones.

### 8.6 eBPF Bypass Attempts

**Scenario:** A compromised workload attempts to bypass the eBPF firewall by manipulating its cgroup, using raw sockets, or exploiting kernel vulnerabilities.

**Mitigations:**

- Each container runs in its own user namespace with Docker's default capability set, which includes `CAP_NET_RAW` and excludes `CAP_NET_ADMIN` and `CAP_SYS_ADMIN`. Bun creates the container's network namespace before runc starts it, so the node's user namespace owns it, and the kernel checks the network capabilities there, where the container has none: raw sockets, `ip link` and TUN devices fail with `EPERM` (#1427). A runtime knob that asks for a network capability is refused for the same reason.
- Docker's default seccomp filter refuses `bpf` and the other calls that could reach the programs or maps, and `no_new_privs` is set (agent-bun §8.4).
- Cgroup IDs are assigned by the kernel at container creation and cannot be changed by unprivileged processes.
- The eBPF programs are attached at the cgroup level for IPv4 and IPv6 connect and UDP sendmsg operations (`BPF_CGROUP_INET4_CONNECT`, `BPF_CGROUP_INET6_CONNECT`, `BPF_CGROUP_UDP4_SENDMSG`, `BPF_CGROUP_UDP6_SENDMSG`).
- The `reliaburger_isolation` nftables table enforces namespace isolation on the forward path for any packet that doesn't pass a socket hook, raw sockets included.
- The nftables perimeter layer provides defense-in-depth: even if a workload bypasses eBPF, the nftables rules on the destination node enforce cluster perimeter policy.

### 8.7 Confused Deputy (OIDC Token Replay)

**Scenario:** A JWT token intended for one service is intercepted and replayed against a different service.

**Mitigation:** Every JWT includes the audience `spiffe://CLUSTER_NAME`. The verifying service must check that it is the intended audience in the `aud` claim. Per-app audiences for cloud IAM federation (e.g., `sts.amazonaws.com` configured via `[app.NAME.identity]`) are **planned but not yet emitted** — today the `aud` claim carries only `spiffe://CLUSTER_NAME`, so cloud-provider audience federation does not work until that ships (§6.6).

---

## 9. Performance

### 9.1 CSR Round-Trip Latency

The CSR flow (worker generates keypair, sends CSR to council, council validates and signs, returns certificate) adds latency only at certificate rotation time, not on every connection.

| Operation | Expected Latency |
|-----------|-----------------|
| Keypair generation (ECDSA P-256) | < 1 ms |
| CSR creation and serialisation | < 1 ms |
| Network round-trip to council (same datacenter) | 1-5 ms |
| CSR validation (check Meat state) | < 1 ms |
| Certificate signing (ECDSA P-256) | < 1 ms |
| **Total CSR round-trip** | **2-10 ms** |

This occurs once every 30 minutes per workload instance. For a node running 50 workloads, that is 50 CSRs every 30 minutes, or roughly 1.7 CSRs per minute -- negligible load on the council.

### 9.2 CRL Check Overhead

The CRL is a list of revoked serial numbers cached in memory. The check is a hash set lookup on every inbound mTLS handshake.

| Metric | Value |
|--------|-------|
| CRL lookup (hash set, typical size < 100 entries) | < 100 ns |
| Memory overhead per node | < 1 KB for typical CRL sizes |
| Impact on mTLS handshake latency | Unmeasurable (< 0.1% of handshake time) |

### 9.3 nftables Rule Count Limits

The nftables ruleset is kept minimal by design:

| Rule Category | Typical Count |
|---------------|--------------|
| Perimeter rules (input chain) | 5-10 static rules |
| Perimeter rules (forward filter chain, for connections the port map rewrote) | 4 static rules |
| Cluster nodes set | 1 set, N entries (N = cluster size) |
| Admin CIDRs set | 1 set, typically < 10 entries |
| Published host ports set (`published`, per family) | 1 set, one entry per published port |
| Per-app egress sets | 1 set per app with egress config |
| Per-app egress set entries | Typically < 50 IPs per app |

nftables handles thousands of set entries efficiently (O(1) lookup via hash sets). The `reliaburger` table is reconciled every 30 seconds and on cluster membership changes; the perimeter's `reliaburger_fw` table on membership changes and whenever the published ports change, with a single `add element` ahead of each launch in between.

### 9.4 eBPF Firewall Check Cost

The eBPF firewall check happens inside the `connect()` interceptor, alongside the existing Onion service discovery logic.

| Metric | Value |
|--------|-------|
| BPF map lookup (firewall_map, per-connection) | < 200 ns |
| Memory per firewall rule entry | 16 bytes (source cgroup ID + dest cgroup ID) |
| Impact on connection establishment | Unmeasurable in application-level benchmarks |

The eBPF check is a single BPF hash map lookup. It does not allocate memory, does not make syscalls, and does not copy data to userspace. For UDP, the `sendmsg()` interceptor adds the same cost per datagram.

### 9.5 Secret Decryption Overhead

Secret decryption occurs at workload start time, not at runtime.

| Operation | Expected Latency |
|-----------|-----------------|
| age decryption per secret value | < 1 ms |
| Network round-trip to council for decryption | 1-5 ms |
| Typical app with 5-10 secrets | 5-50 ms total at start |

Decrypted values are held in memory and injected as env vars. There is no per-request decryption overhead.

---

## 10. Testing Strategy

### 10.1 PKI Rotation Testing

- **Unit tests:** Verify that `relish ca rotate` generates valid intermediate CAs, that the dual-signing period trusts both old and new CAs, and that certificates issued by the old CA continue validating until expiry.
- **Integration tests:** Spin up a 3-node council cluster. Issue workload certificates. Rotate the Workload CA. Verify that existing workloads continue operating (old certs still valid) and that new CSRs are signed by the new CA.
- **Root rotation test:** Provide the sealed root CA backup, rotate the root, verify cross-signing works, verify all intermediates are re-issued under the new root.

### 10.2 Certificate Expiry Simulation

- **Grace period test** *(planned with the grace period, §5.3)*: Start a workload, then make the council unreachable. Verify that the workload certificate enters grace period extension after the normal lifetime. Verify that `relish wtf` reports the grace-extended certificate. Verify that after the grace period (default 5 hours total), the certificate is no longer accepted.
- **Hard expiry test** *(planned)*: Verify that workloads lose mTLS exactly at the certificate lifetime boundary. Today that's the only behaviour; `cert_grace_period` isn't a key Bun parses.
- **Clock skew test:** Simulate clock skew between worker and council nodes. Verify that certificates with `not_before` in the future are rejected, and that near-expiry certificates trigger early rotation.

### 10.3 Firewall Verification

- **nftables perimeter test:** From outside the cluster, attempt to connect to management ports and app ports. Verify that connections are rejected unless originating from cluster nodes, `bootstrap_peers`, or (API port only) `operator_cidrs`. Implemented for `operator_cidrs` as `operator_cidr_reaches_the_api_port_but_not_cluster_ports` in `tests/owned_network.rs`, which applies the real ruleset in a throwaway network namespace, and for published host ports as `an_outsider_reaches_an_unused_port_in_the_range_but_not_the_published_ones` there too, which also rebuilds the set as a restarted Bun would.
- **eBPF firewall test:** Deploy two apps in different namespaces with `allow_from` restrictions (`allow_from` only opens cross-namespace paths; apps in one namespace always reach each other). Verify that unauthorized apps receive `EPERM`. Verify that authorised apps connect successfully. Verify that apps in different namespaces cannot communicate without explicit cross-namespace rules.
- **Egress allowlist test:** Deploy an app with an `egress` block. Verify that TCP and UDP connections to allowed IPv4/IPv6 destinations succeed and connections to disallowed destinations are dropped. Verify DNS resolution refresh by changing the DNS record and confirming the eBPF maps update.
- **`relish firewall test` integration** *(planned: the command doesn't exist; `relish path` answers the question today)*: Verify that the `--from` / `--to` diagnostic command accurately reports whether a connection would be permitted.

### 10.4 Join Token Security

- **Expiry test:** Create a join token, wait for the TTL to expire, attempt to use it. Verify rejection.
- **Single-use test:** Create a join token, use it to join a node, attempt to use the same token for a second node. Verify rejection.
- **TPM attestation test:** Enable `node_attestation = "tpm"`, attempt to join with a valid token but without a trusted TPM endorsement key. Verify rejection.

### 10.5 Secret Encryption Round-Trip

- **Encrypt/decrypt test:** Encrypt a value with the cluster's public key. Deploy an app referencing the encrypted value. Verify that the workload receives the correct plaintext as an env var.
- **Namespace isolation test:** Encrypt a value with namespace A's public key. Attempt to use it in namespace B's app. Verify decryption failure. Implemented as `a_value_sealed_for_one_namespace_fails_closed_in_another` and `a_value_sealed_with_the_clusters_key_is_refused_and_says_to_seal_it_for_the_namespace` (`src/bun/agent/tests/namespace_secrets.rs`), and at the council as `a_value_sealed_for_one_namespace_never_opens_in_another_that_says_nothing_about_keys` (`src/bun/namespace_keys.rs`).
- **Key rotation test:** Encrypt values with key generation N. Run `relish secret rotate`. Verify that old ciphertexts still decrypt (old key is read-only). Encrypt new values with generation N+1. Run `relish secret rotate --finalize`. Verify that old ciphertexts no longer decrypt.

### 10.6 CRL Distribution

- **Revocation test:** Join a node, retire it with `relish decommission-node`, attempt communication from it. Verify rejection on all other nodes. The unit form is `retired_node_identity_refuses_every_serial_and_allows_fresh_enrolment` (`src/sesame/mtls.rs`). Revoking by serial is planned with `relish ca revoke` (#362).
- **Propagation timing test:** Retire a node and measure the time until every node refuses it. Verify it's within one five-second refresh after the entry commits.
- **Stale CRL test:** Disconnect a node before CRL distribution, then reconnect. Verify that the node receives the updated CRL on reconnection.

### 10.7 Audit Logging

- **Durable audit tests (shipped, #685):** a record survives a restart and the log stays within its bound, dropping the oldest segment first (`src/bun/audit.rs`); job events can't evict an audit record (`job_events_cannot_evict_audit_records`); apply, exec, delete, upgrade and decommission are recorded with principal, namespace and source address, and a fault's record carries its namespace and override flags (`src/bun/api/audit_tests.rs`); only a cluster-wide Admin reads the log, never the service principal; a token created before a Bun restart is listed after it (`tests/suite/security_integration.rs`); and `?cluster=true` merges every node (`cluster_audit_query_merges_every_node`, `make test-cluster`).

- **Token audit test:** Use an API token to perform operations. Verify that `relish token list` shows the correct `last_used` timestamp.
- **Secret decryption audit test:** Deploy an app with encrypted secrets. Verify that `relish events --type secret` shows the decryption events with correct app, node, and timestamp.
- **Egress DNS change audit test:** Change the DNS record for a hostname in an egress allowlist. Verify that an audit event is logged when Bun updates the eBPF maps.

---

## 11. Prior Art

### 11.1 Kubernetes

**RBAC and ServiceAccount tokens:** Kubernetes uses Role-Based Access Control with ServiceAccount tokens mounted into pods. Tokens were originally long-lived JWTs (never expired), which was a known security weakness. Kubernetes 1.22+ introduced bound service account tokens with audience, expiry, and object binding. Reliaburger's approach is similar in spirit (short-lived, scoped tokens) but simpler: there is no RBAC policy engine, just three roles (admin, deployer, read-only) with optional app/namespace scoping. This covers the common case without the complexity of Kubernetes' Role/ClusterRole/RoleBinding hierarchy.

**PKI:** Kubernetes uses a single CA by default (though kubeadm supports front-proxy CA and etcd CA separately). The kubelet certificate rotation was added later and requires explicit opt-in. Reliaburger's three-intermediate-CA hierarchy is stricter from day one, and workload certificate rotation is automatic and mandatory.

**NetworkPolicy:** Kubernetes NetworkPolicy requires a CNI plugin that supports it (Calico, Cilium, etc.). Many clusters run without any NetworkPolicy enforcement. The policy model is namespace-scoped and uses label selectors. Reliaburger's approach is fundamentally different: namespace isolation is enforced by default (no configuration required), and declared per-app egress rules use eBPF at the socket level (not packet filtering). Those declared rules are deny-by-default. The cluster-wide default for apps with no rule is still planned, so we must not describe the current system as globally default-deny. There is no separate "policy controller" -- the enforcement is built into Bun and Onion.

**References:**

- [Kubernetes PKI certificates and requirements](https://kubernetes.io/docs/setup/best-practices/certificates/)
- [Kubernetes RBAC documentation](https://kubernetes.io/docs/reference/access-authn-authz/rbac/)
- [Kubernetes NetworkPolicy](https://kubernetes.io/docs/concepts/services-networking/network-policies/)

### 11.2 SPIFFE and SPIRE

SPIFFE (Secure Production Identity Framework for Everyone) defines the identity format: the `spiffe://` URI scheme, the X.509-SVID (certificate with SPIFFE URI in SAN), and the JWT-SVID. SPIRE is the reference implementation providing a server and per-node agent.

Reliaburger uses the SPIFFE identity format for compatibility -- external systems that trust SPIFFE URIs work with Reliaburger identities. However, Reliaburger does not use SPIRE because the problems SPIRE solves are already handled:

- **Workload attestation:** SPIRE inspects container metadata via the kubelet API. Bun started the container and knows its identity directly.
- **Certificate issuance:** SPIRE server is the CA. Reliaburger has a dedicated Workload CA (intermediate), with council signing CSRs.
- **Certificate rotation:** SPIRE agent rotates via SDS API. Bun writes to tmpfs on a 30-minute schedule.
- **Registration:** SPIRE requires workloads to be registered before receiving identity. Reliaburger assigns identity automatically from app configuration.
- **OIDC federation:** SPIRE requires separate OIDC discovery server configuration. Reliaburger builds it into the cluster API.

**What we borrow:** The `spiffe://` URI format, the X.509-SVID certificate structure, the trust domain concept.

**What we do differently:** No separate SPIRE server or agent binary. No registration step. Identity is automatic for every workload.

**References:**

- [SPIFFE specification](https://spiffe.io/docs/latest/spiffe-about/overview/)
- [SPIFFE ID format](https://github.com/spiffe/spiffe/blob/main/standards/SPIFFE-ID.md)
- [SPIRE documentation](https://spiffe.io/docs/latest/spire-about/)

### 11.3 Consul Connect

HashiCorp Consul Connect provides service mesh with mTLS and intention-based authorisation. It uses a built-in CA (or Vault as an external CA) and issues SPIFFE-compatible certificates. Connect requires sidecar proxies (Envoy) for transparent mTLS.

Reliaburger's approach is similar in using built-in CA and SPIFFE identities, but different in that there are no sidecar proxies. Workloads that want mTLS configure it themselves using the identity files at `/var/run/reliaburger/identity/`. Network-level access control is handled by eBPF and nftables, not by a service mesh proxy.

### 11.4 Istio Security Architecture

Istio provides mTLS between services via Envoy sidecar proxies. Citadel (now istiod) is the CA that issues SPIFFE-compatible certificates. Istio uses the SDS (Secret Discovery Service) API for certificate delivery. Authorisation policies use a declarative model similar to Kubernetes NetworkPolicy but richer (L7 attributes, JWT claims, etc.).

Reliaburger borrows the concept of automatic mTLS identity but avoids the sidecar proxy model entirely. The CSR model (worker generates keypair, council signs) is similar to how Citadel operates, but without the SDS API layer -- Bun writes files directly.

**References:**

- [Istio Security Architecture](https://istio.io/latest/docs/concepts/security/)

### 11.5 cert-manager

cert-manager is a Kubernetes add-on that automates certificate lifecycle management. It supports multiple issuers (Let's Encrypt, Vault, self-signed, etc.) and integrates with Kubernetes Secrets and Ingress resources.

Reliaburger's Ingress CA serves a similar purpose to cert-manager's self-signed/CA issuer for internal certificates. Public-facing certificates currently come from an operator-supplied certificate/key pair. Direct ACME (Let's Encrypt) support remains a possible post-v1 feature. The workload identity certificate rotation is analogous to cert-manager's Certificate resources but is fully automatic and requires no CRDs or annotations.

### 11.6 HashiCorp Vault

Vault provides secret management, PKI, and identity. Its PKI secrets engine can issue X.509 certificates. Its transit engine encrypts data. Its auth methods support many identity providers.

Reliaburger's age-based secret encryption is much simpler than Vault but covers the common case (encrypted secrets in git). Reliaburger's PKI is built-in rather than delegated to Vault. For teams that need Vault's advanced features (dynamic secrets, leasing, audit backends), Reliaburger's workload identity certificates can authenticate to Vault via the cert auth method.

**What we borrow:** The concept of short-lived certificates as a substitute for revocation. The asymmetric encryption model for secrets at rest.

**What we do differently:** No separate Vault server. No dynamic secrets or leasing. Secrets are encrypted in git, not fetched from an API at runtime. Built-in CA instead of Vault PKI engine.

---

## 12. Libraries and Dependencies

| Crate | Purpose | Notes |
|-------|---------|-------|
| **rustls** | TLS implementation for all inter-node mTLS and API TLS. | Pure Rust, no OpenSSL dependency. Supports certificate verification callbacks for CRL checking. |
| **rcgen** | X.509 certificate generation and CSR creation. | Used by `relish init` for CA generation and by Bun for creating workload CSRs. |
| **ring** | Cryptographic primitives: ECDSA key generation, AES-256-GCM encryption/decryption, HKDF key derivation, SHA-256 hashing (including API and join token digests). | The core crypto library. No unsafe code, constant-time operations. |
| **age** | Asymmetric encryption for secrets (`ENC[AGE:...]` values). | Rust implementation of the age encryption format. Used for secret encryption/decryption and root CA key sealing. |
| **x509-parser** | Parsing and validating X.509 certificates and CRLs. | Used for certificate chain validation and CRL parsing. `relish ca status` is planned (#362). |
| **pem** | PEM encoding/decoding for certificates and keys. | Used for writing certificate files to workload identity mounts. |

---

## 13. Open Questions

### 13.1 OCSP vs CRL

The current design uses CRL (Certificate Revocation List) for node certificate revocation. OCSP (Online Certificate Status Protocol) is an alternative that provides real-time revocation checking.

**Arguments for staying with CRL:**

- The CRL is small (< 100 entries for typical clusters) and distributed proactively via the reporting tree.
- CRL checks are a local hash set lookup with zero network overhead per handshake.
- The cluster already has a distribution mechanism (reporting tree) that delivers the CRL in under 2 seconds.
- OCSP would require a responder service, adding a new dependency and failure mode.

**Arguments for OCSP:**

- Real-time status: no propagation delay at all.
- Standard protocol: external systems could query the OCSP responder.
- OCSP stapling could be used to avoid the responder being a bottleneck.

**Current decision:** CRL. The reporting tree provides near-real-time distribution, and the simplicity of a local hash set lookup outweighs OCSP's marginal latency improvement. Revisit if external systems need real-time revocation checking.

### 13.2 Hardware Key Storage Without TPM

Not all environments have TPM 2.0. The current fallback (HKDF from the node certificate's private key) protects against offline disk access but not against an attacker with both disk and key material.

**Options under consideration:**

- **PKCS#11 / HSM integration:** Support external HSMs (e.g., YubiHSM, AWS CloudHSM) for CA key storage. This is significantly more complex and environment-specific.
- **Software-based sealed storage:** Use a key derived from multiple inputs (node certificate, cluster secret, and a user-provided passphrase) to approximate the binding that TPM provides.
- **SGX/SEV enclaves:** Use hardware enclaves for key operations on supported hardware. This is highly platform-specific.

**Current decision:** TPM is optional. The non-TPM path provides reasonable security for most environments. HSM integration is deferred until there is concrete user demand.

### 13.3 External CA Integration

Some organisations require that all certificates chain to a corporate root CA rather than a self-signed cluster root.

**Options under consideration:**

- **External root CA:** Allow `relish init --external-ca <cert> --external-key <key>` to use an externally provided root CA instead of generating one. The intermediate CAs would still be managed by Reliaburger.
- **External intermediate CA:** Allow the Node CA, Workload CA, or Ingress CA to be externally managed, with the council acting as a registration authority (RA) rather than a CA.
- **ACME for workload certs:** Use ACME protocol to obtain workload certificates from an external CA. This would require the external CA to support SPIFFE URIs in SANs.

**Current decision:** Deferred. The self-contained PKI is simpler to operate and does not depend on external infrastructure availability. External CA integration will be designed when a concrete use case emerges.

### 13.4 Multi-Cluster Trust Federation

When multiple Reliaburger clusters need to communicate, their workloads need to verify each other's identities. Options include cross-signing root CAs, a shared trust bundle, or a federation server.

**Current decision:** Not in scope for v1. Each cluster is a self-contained trust domain. Cross-cluster communication can use the OIDC federation mechanism (each cluster trusts the other's OIDC endpoint) as a near-term workaround.

### 13.5 Certificate Transparency Logging

Should the cluster maintain a certificate transparency (CT) log of all issued certificates for audit purposes?

**Arguments for:** Complete audit trail of every certificate ever issued. Detect rogue certificate issuance.

**Arguments against:** Additional storage and complexity. Short-lived workload certificates (1 hour, rotated every 30 minutes) would generate a very high volume of CT log entries. The CSR validation already ensures certificates match scheduling state.

**Current decision:** Deferred. The CSR validation mechanism provides the integrity guarantee that CT logging would provide (certificates cannot be issued for unscheduled workloads). A lightweight issuance log (serial number, subject, timestamp) may be added without full CT log infrastructure.
