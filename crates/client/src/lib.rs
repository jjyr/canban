//! Shared Canban client core built on `canban-transport` (`Noise_XX` E2EE, `yamux/1`, public-key
//! device auth, Tailscale WhoIs), pluggable [`HostConnector`] transport adapters,
//! [`SingleHostSession`] for lightweight CLI calls, [`MultiHostClient`] (aliased as
//! [`RemoteClient`]) for supervised multi-host UIs, runtime [`ClientCapabilities`], and
//! `canban-sync` offline synchronization.
pub mod capabilities;
pub mod connector;
mod entity_router;
mod env_replication;
pub mod multi_host;
pub mod pairing;
pub mod preferences;
pub mod push;
mod push_supervisor;
mod remote_updater;
pub mod session;
mod slot;
mod snippet_replication;
pub mod store;

pub use canban_context::FsDurability;
pub use capabilities::{
    ClientCapabilities, GlobalEnvSyncProvider, LocalDiscoveryProvider, LocalHostDriver,
    SshCapabilityProvider, TailscalePeerConnectResult,
};
pub use connector::{
    CompositeConnector, ConnectFuture, ConnectedTransport, ConnectionLease, HostConnector,
    TcpConnector,
};
pub use multi_host::{
    ClientEvent, HostLeakProbe, MultiHostClient, MultiHostClientOptions, RemoteClient,
    RemoteClientConfig, RemoteTransportWireSnapshot,
};
pub use pairing::{
    AddrProbeResult, PairingInvite, format_pairing_uri, is_tailscale_ip, parse_pairing_invite,
    parse_tailscale_host_input, probe_addr, probe_addr_blocking,
};
pub use session::{
    ApiMismatchError, HandshakeInfo, SessionConnectRequest, SingleHostSession,
    load_cli_client_keypair, parse_endpoint, rpc_once, rpc_tcp_once,
};
pub use store::{
    CredentialHostStore, CredentialStore, FileCredentialStore, HostStore, InlineHostsFileStore,
    MemoryCredentialStore, load_or_create_client_keypair_with_store,
};
