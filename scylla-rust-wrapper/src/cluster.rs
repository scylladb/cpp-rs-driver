use crate::argconv::*;
use crate::cass_error::CassError;
use crate::cass_host_listener_types::CassHostListenerCallback;
use crate::config_value::MaybeUnsetConfig;
use crate::cql_types::CassConsistency;
use crate::cql_types::uuid::CassUuid;
use crate::exec_profile::{
    CassExecProfile, EmptyProfileName, ExecProfileName, exec_profile_builder_modify,
};
use crate::host_listener::CCallbackBasedHostListener;
use crate::load_balancing::{
    CassHostFilter, DcRestriction, LoadBalancingConfig, LoadBalancingKind,
};
use crate::logging::init_logging;
use crate::retry_policy::CassRetryPolicy;
use crate::runtime::{RUNTIMES, Runtime};
use crate::ssl::CassSsl;
use crate::timestamp_generator::CassTimestampGen;
use crate::types::*;
use openssl::ssl::SslContextBuilder;
use openssl_sys::SSL_CTX_up_ref;
use rand::seq::SliceRandom;
use scylla::authentication::PlainTextAuthenticator;
use scylla::client::client_routes::{
    ClientRoutesConfig, ClientRoutesConfigError, ClientRoutesProxy,
};
use scylla::client::execution_profile::ExecutionProfileBuilder;
use scylla::client::session::SessionConfig;
use scylla::client::{PoolSize, SelfIdentity, WriteCoalescingDelay};
use scylla::frame::Compression;
use scylla::policies::host_filter::HostFilter;
use scylla::policies::host_listener::HostListener;
use scylla::policies::load_balancing::LatencyAwarenessBuilder;
use scylla::policies::reconnect::{ConstantReconnectPolicy, ExponentialReconnectPolicy};
use scylla::policies::retry::{DefaultRetryPolicy, RetryPolicy};
use scylla::policies::speculative_execution::SimpleSpeculativeExecutionPolicy;
use scylla::policies::timestamp_generator::{MonotonicTimestampGenerator, TimestampGenerator};
use scylla::routing::ShardAwarePortRange;
use scylla::statement::{Consistency, SerialConsistency};
use std::collections::HashMap;
use std::convert::TryInto;
use std::future::Future;
use std::net::IpAddr;
use std::num::{NonZero, NonZeroUsize};
use std::os::raw::{c_int, c_uint, c_void};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use crate::cass_compression_types::CassCompressionType;

// According to `cassandra.h` the defaults for
// - consistency for statements is LOCAL_QUORUM,
pub(crate) const DEFAULT_CONSISTENCY: Consistency = Consistency::LocalQuorum;
// - serial consistency for statements is LOCAL_SERIAL. This is different from CPP Driver's ANY - see
//   https://github.com/scylladb/cpp-rs-driver/issues/335 for context.
const DEFAULT_SERIAL_CONSISTENCY: Option<SerialConsistency> = Some(SerialConsistency::LocalSerial);
// - request client timeout is 12000 millis,
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(12000);
// - dns resolve timeout is 2000 millis. Note that this is different from Rust Driver default (5000).
const DEFAULT_DNS_RESOLVE_TIMEOUT: Duration = Duration::from_millis(2000);
// - fetching schema metadata is true
const DEFAULT_DO_FETCH_SCHEMA_METADATA: bool = true;
// - schema agreement timeout is 10000 millis,
const DEFAULT_MAX_SCHEMA_WAIT_TIME: Duration = Duration::from_millis(10000);
// - schema agreement interval is 200 millis.
// This default is taken from rust-driver, since this option is an extension to CPP RS Driver.
const DEFAULT_SCHEMA_AGREEMENT_INTERVAL: Duration = Duration::from_millis(200);
// - setting TCP_NODELAY is true
const DEFAULT_SET_TCP_NO_DELAY: bool = true;
// - connection pool size is 1 per shard
const DEFAULT_CONNECTION_POOL_SIZE: PoolSize = PoolSize::PerShard(NonZeroUsize::new(1).unwrap());
// - enabling write coalescing
const DEFAULT_ENABLE_WRITE_COALESCING: bool = true;
// - write coalescing delay
const DEFAULT_WRITE_COALESCING_DELAY: WriteCoalescingDelay =
    WriteCoalescingDelay::SmallNondeterministic;
// - connect timeout is 5000 millis
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(5000);
// - keepalive interval is 30 secs
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
// - keepalive timeout is 60 secs
const DEFAULT_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(60);
// - TCP keepalive interval (actually: delay before the first keepalive
//   probe is sent) is 0 sec in the CPP Driver. However, libuv started
//   to reject such configuration on purpose since 1.49, so let's follow
//   its reasoning and set it to more.
//   1 sec could make sense, but Rust driver warns if it's not greater
//   than 1 sec (for performance reasons), so let's set 2 secs..
const DEFAULT_TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
// - default local ip address is arbitrary
const DEFAULT_LOCAL_IP_ADDRESS: Option<IpAddr> = None;
// - default shard aware local port range is ephemeral range
const DEFAULT_SHARD_AWARE_LOCAL_PORT_RANGE: ShardAwarePortRange =
    ShardAwarePortRange::EPHEMERAL_PORT_RANGE;

const DRIVER_NAME: &str = "ScyllaDB CPP RS Driver";
const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct CassCluster {
    /// Number of threads in the tokio runtime thread pool.
    ///
    /// Specified with `cass_cluster_set_num_threads_io`.
    /// If not set, the default tokio runtime is used.
    num_threads_io: Option<usize>,

    session_config: SessionConfig,
    default_execution_profile_builder: ExecutionProfileBuilder,
    execution_profile_map: HashMap<ExecProfileName, CassExecProfile>,

    contact_points: Vec<String>,
    port: u16,

    load_balancing_config: LoadBalancingConfig,

    use_beta_protocol_version: bool,
    auth_username: Option<String>,
    auth_password: Option<String>,

    client_id: Option<uuid::Uuid>,
    shuffle_contact_points: bool,
    client_routes_proxies: Vec<ClientRoutesProxy>,
}

impl CassCluster {
    /// Gets the runtime that has been set for the cluster.
    /// If no runtime has been set yet, it creates a default runtime
    /// and makes it cached in the global `Runtimes` instance.
    pub(crate) fn get_runtime(&self) -> Arc<Runtime> {
        let mut runtimes = RUNTIMES.lock().unwrap();

        if let Some(num_threads_io) = self.num_threads_io {
            // If the number of threads is set, we create a runtime with that number of threads.
            runtimes.n_thread_runtime(num_threads_io)
        } else {
            // Otherwise, we use the default runtime.
            runtimes.default_runtime()
        }
        .unwrap_or_else(|err| panic!("Failed to create an async runtime: {err}"))
    }

    pub(crate) fn execution_profile_map(&self) -> &HashMap<ExecProfileName, CassExecProfile> {
        &self.execution_profile_map
    }

    #[inline]
    pub(crate) fn get_client_id(&self) -> Option<uuid::Uuid> {
        self.client_id
    }

    pub(crate) fn build_host_filter(&self) -> Arc<dyn HostFilter> {
        CassHostFilter::new_from_lbp_configs(
            std::iter::once(&self.load_balancing_config).chain(
                self.execution_profile_map
                    .values()
                    // Filter out the profiles that do not have specified base LBP.
                    // If base LBP is not specified, the extensions such as filtering
                    // are simply ignored - default (cluster) LBP is used.
                    .filter_map(|exec_profile| {
                        exec_profile
                            .load_balancing_config
                            .load_balancing_kind
                            .as_ref()
                            .map(|_| &exec_profile.load_balancing_config)
                    }),
            ),
        )
    }
}

// Utilities for integration testing
#[cfg(cpp_integration_testing)]
impl CassCluster {
    #[inline]
    pub(crate) fn get_session_config(&self) -> &scylla::client::session::SessionConfig {
        &self.session_config
    }

    #[inline]
    pub(crate) fn get_port(&self) -> u16 {
        self.port
    }

    #[inline]
    pub(crate) fn get_contact_points(&self) -> &[String] {
        &self.contact_points
    }
}

impl FFI for CassCluster {
    type Origin = FromBox;
}

impl CassCluster {
    // We want to make sure that the returned future does not depend
    // on the provided &CassCluster, hence the `static here.
    pub(crate) fn build_session_config(&self) -> impl Future<Output = SessionConfig> + 'static {
        let mut execution_profile_builder = self.default_execution_profile_builder.clone();
        let load_balancing_config = self.load_balancing_config.clone();
        let mut session_config = self.session_config.clone();
        let known_nodes = self
            .contact_points
            .iter()
            .map(|cp| format!("{}:{}", cp, self.port));
        if self.shuffle_contact_points {
            let mut collected_contact_points = known_nodes.collect::<Vec<_>>();
            collected_contact_points.shuffle(&mut rand::rng());
            session_config.add_known_nodes(collected_contact_points);
        } else {
            session_config.add_known_nodes(known_nodes);
        }

        if let (Some(username), Some(password)) = (&self.auth_username, &self.auth_password) {
            session_config.authenticator = Some(Arc::new(PlainTextAuthenticator::new(
                username.clone(),
                password.clone(),
            )));
        }

        if !self.client_routes_proxies.is_empty() {
            let Ok(client_routes_config) =
                ClientRoutesConfig::new(self.client_routes_proxies.clone()).map_err(|err| {
                    #[deny(clippy::wildcard_enum_match_arm)]
                    match err {
                        ClientRoutesConfigError::EmptyConnectionIds => {
                            unreachable!("the list of Client Routes proxies is not empty")
                        }
                        _ => unreachable!("clippy testifies that the match is exhaustive"),
                    }
                });
            session_config.client_routes_config = Some(client_routes_config);
        }

        async move {
            let load_balancing = load_balancing_config.clone().build().await;
            execution_profile_builder =
                execution_profile_builder.load_balancing_policy(load_balancing);
            session_config.default_execution_profile_handle =
                execution_profile_builder.build().into_handle();
            session_config
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_new() -> CassOwnedExclusivePtr<CassCluster, CMut> {
    init_logging();

    let default_execution_profile_builder = ExecutionProfileBuilder::default()
        .consistency(DEFAULT_CONSISTENCY)
        .serial_consistency(DEFAULT_SERIAL_CONSISTENCY)
        .request_timeout(Some(DEFAULT_REQUEST_TIMEOUT))
        .retry_policy(Arc::new(DefaultRetryPolicy::new()))
        .speculative_execution_policy(None);
    // Load balancing is set in LoadBalancingConfig::build().
    // The default load balancing policy is DCAware in CPP Driver.
    // NOTE: CPP Driver initializes the local DC to the first node the client
    // connects to. This is tricky, a possible footgun, and hard to be done with
    // the current Rust driver implementation, which is why do don't use DC awareness
    // by default.

    /* Default config options - according to `cassandra.h`:
     * ```c++
     * // Cluster-level defaults
     * #define CASS_DEFAULT_CONNECT_TIMEOUT_MS 5000
     * #define CASS_DEFAULT_HEARTBEAT_INTERVAL_SECS 30
     * #define CASS_DEFAULT_HOSTNAME_RESOLUTION_ENABLED false
     * #define CASS_DEFAULT_IDLE_TIMEOUT_SECS 60
     * #define CASS_DEFAULT_LOG_LEVEL CASS_LOG_WARN
     * #define CASS_DEFAULT_MAX_PREPARES_PER_FLUSH 128
     * #define CASS_DEFAULT_MAX_REUSABLE_WRITE_OBJECTS UINT_MAX
     * #define CASS_DEFAULT_MAX_SCHEMA_WAIT_TIME_MS 10000
     * #define CASS_DEFAULT_NUM_CONNECTIONS_PER_HOST 1
     * #define CASS_DEFAULT_PREPARE_ON_ALL_HOSTS true
     * #define CASS_DEFAULT_PREPARE_ON_UP_OR_ADD_HOST true
     * #define CASS_DEFAULT_PORT 9042
     * #define CASS_DEFAULT_QUEUE_SIZE_IO 8192
     * #define CASS_DEFAULT_CONSTANT_RECONNECT_WAIT_TIME_MS 2000u
     * #define CASS_DEFAULT_EXPONENTIAL_RECONNECT_BASE_DELAY_MS \
     *   CASS_DEFAULT_CONSTANT_RECONNECT_WAIT_TIME_MS
     * #define CASS_DEFAULT_EXPONENTIAL_RECONNECT_MAX_DELAY_MS 600000u // 10 minutes
     * #define CASS_DEFAULT_RESOLVE_TIMEOUT_MS 5000
     * #define CASS_DEFAULT_TCP_KEEPALIVE_DELAY_SECS 0
     * #define CASS_DEFAULT_TCP_KEEPALIVE_ENABLED true
     * #define CASS_DEFAULT_TCP_NO_DELAY_ENABLED true
     * #define CASS_DEFAULT_THREAD_COUNT_IO 1
     * #define CASS_DEFAULT_USE_TOKEN_AWARE_ROUTING true
     * #define CASS_DEFAULT_USE_SNI_ROUTING false
     * #define CASS_DEFAULT_USE_BETA_PROTOCOL_VERSION false
     * #define CASS_DEFAULT_USE_RANDOMIZED_CONTACT_POINTS true
     * #define CASS_DEFAULT_USE_SCHEMA true
     * #define CASS_DEFAULT_COALESCE_DELAY 200
     * #define CASS_DEFAULT_NEW_REQUEST_RATIO 50
     * #define CASS_DEFAULT_NO_COMPACT false
     * #define CASS_DEFAULT_CQL_VERSION "3.0.0"
     * #define CASS_DEFAULT_MAX_TRACING_DATA_WAIT_TIME_MS 15
     * #define CASS_DEFAULT_RETRY_TRACING_DATA_WAIT_TIME_MS 3
     * #define CASS_DEFAULT_TRACING_CONSISTENCY CASS_CONSISTENCY_ONE
     * #define CASS_DEFAULT_HISTOGRAM_REFRESH_INTERVAL_NO_REFRESH 0
     *
     * // Request-level defaults
     * #define CASS_DEFAULT_CONSISTENCY CASS_CONSISTENCY_LOCAL_QUORUM
     * #define CASS_DEFAULT_REQUEST_TIMEOUT_MS 12000u
     * #define CASS_DEFAULT_SERIAL_CONSISTENCY CASS_CONSISTENCY_LOCAL_SERIAL
     *
     *  Config()
     *    : port_(CASS_DEFAULT_PORT)
     *    , protocol_version_(ProtocolVersion::highest_supported())
     *    , use_beta_protocol_version_(CASS_DEFAULT_USE_BETA_PROTOCOL_VERSION)
     *    , thread_count_io_(CASS_DEFAULT_THREAD_COUNT_IO)
     *    , queue_size_io_(CASS_DEFAULT_QUEUE_SIZE_IO)
     *    , core_connections_per_host_(CASS_DEFAULT_NUM_CONNECTIONS_PER_HOST)
     *    , reconnection_policy_(new ExponentialReconnectionPolicy())
     *    , connect_timeout_ms_(CASS_DEFAULT_CONNECT_TIMEOUT_MS)
     *    , resolve_timeout_ms_(CASS_DEFAULT_RESOLVE_TIMEOUT_MS)
     *    , max_schema_wait_time_ms_(CASS_DEFAULT_MAX_SCHEMA_WAIT_TIME_MS)
     *    , max_tracing_wait_time_ms_(CASS_DEFAULT_MAX_TRACING_DATA_WAIT_TIME_MS)
     *    , retry_tracing_wait_time_ms_(CASS_DEFAULT_RETRY_TRACING_DATA_WAIT_TIME_MS)
     *    , tracing_consistency_(CASS_DEFAULT_TRACING_CONSISTENCY)
     *    , coalesce_delay_us_(CASS_DEFAULT_COALESCE_DELAY)
     *    , new_request_ratio_(CASS_DEFAULT_NEW_REQUEST_RATIO)
     *    , log_level_(CASS_DEFAULT_LOG_LEVEL)
     *    , log_callback_(stderr_log_callback)
     *    , log_data_(NULL)
     *    , auth_provider_(new AuthProvider())
     *    , tcp_nodelay_enable_(CASS_DEFAULT_TCP_NO_DELAY_ENABLED)
     *    , tcp_keepalive_enable_(CASS_DEFAULT_TCP_KEEPALIVE_ENABLED)
     *    , tcp_keepalive_delay_secs_(CASS_DEFAULT_TCP_KEEPALIVE_DELAY_SECS)
     *    , connection_idle_timeout_secs_(CASS_DEFAULT_IDLE_TIMEOUT_SECS)
     *    , connection_heartbeat_interval_secs_(CASS_DEFAULT_HEARTBEAT_INTERVAL_SECS)
     *    , timestamp_gen_(new MonotonicTimestampGenerator())
     *    , use_schema_(CASS_DEFAULT_USE_SCHEMA)
     *    , use_hostname_resolution_(CASS_DEFAULT_HOSTNAME_RESOLUTION_ENABLED)
     *    , use_randomized_contact_points_(CASS_DEFAULT_USE_RANDOMIZED_CONTACT_POINTS)
     *    , max_reusable_write_objects_(CASS_DEFAULT_MAX_REUSABLE_WRITE_OBJECTS)
     *    , prepare_on_all_hosts_(CASS_DEFAULT_PREPARE_ON_ALL_HOSTS)
     *    , prepare_on_up_or_add_host_(CASS_DEFAULT_PREPARE_ON_UP_OR_ADD_HOST)
     *    , no_compact_(CASS_DEFAULT_NO_COMPACT)
     *    , is_client_id_set_(false)
     *    , host_listener_(new DefaultHostListener())
     *    , monitor_reporting_interval_secs_(CASS_DEFAULT_CLIENT_MONITOR_EVENTS_INTERVAL_SECS)
     *    , cluster_metadata_resolver_factory_(new DefaultClusterMetadataResolverFactory())
     *    , histogram_refresh_interval_(CASS_DEFAULT_HISTOGRAM_REFRESH_INTERVAL_NO_REFRESH) {
     *    profiles_.set_empty_key(String());
     *
     *    // Assign the defaults to the cluster profile
     *    default_profile_.set_serial_consistency(CASS_DEFAULT_SERIAL_CONSISTENCY);
     *    default_profile_.set_request_timeout(CASS_DEFAULT_REQUEST_TIMEOUT_MS);
     *    default_profile_.set_load_balancing_policy(new DCAwarePolicy());
     *    default_profile_.set_retry_policy(new DefaultRetryPolicy());
     *    default_profile_.set_speculative_execution_policy(new NoSpeculativeExecutionPolicy());
     *  }
     * ```
     */
    let default_session_config = {
        let mut config = SessionConfig::new();

        // Set DRIVER_NAME and DRIVER_VERSION of CPP RS Driver.
        config.identity = SelfIdentity::new()
            .with_custom_driver_name(DRIVER_NAME)
            .with_custom_driver_version(DRIVER_VERSION);

        config.fetch_schema_metadata = DEFAULT_DO_FETCH_SCHEMA_METADATA;
        config.schema_agreement_timeout = DEFAULT_MAX_SCHEMA_WAIT_TIME;
        config.schema_agreement_interval = DEFAULT_SCHEMA_AGREEMENT_INTERVAL;
        config.tcp_nodelay = DEFAULT_SET_TCP_NO_DELAY;
        config.tcp_keepalive_interval = Some(DEFAULT_TCP_KEEPALIVE_INTERVAL);
        config.connect_timeout = DEFAULT_CONNECT_TIMEOUT;
        config.connection_pool_size = DEFAULT_CONNECTION_POOL_SIZE;
        config.enable_write_coalescing = DEFAULT_ENABLE_WRITE_COALESCING;
        config.write_coalescing_delay = DEFAULT_WRITE_COALESCING_DELAY;
        config.keepalive_interval = Some(DEFAULT_KEEPALIVE_INTERVAL);
        config.keepalive_timeout = Some(DEFAULT_KEEPALIVE_TIMEOUT);
        config.local_ip_address = DEFAULT_LOCAL_IP_ADDRESS;
        config.shard_aware_local_port_range = DEFAULT_SHARD_AWARE_LOCAL_PORT_RANGE;
        config.timestamp_generator = Some(Arc::new(MonotonicTimestampGenerator::new()));
        config.hostname_resolution_timeout = Some(DEFAULT_DNS_RESOLVE_TIMEOUT);

        config
    };

    BoxFFI::into_ptr(Box::new(CassCluster {
        num_threads_io: None,

        session_config: default_session_config,
        port: 9042,
        contact_points: Vec::new(),
        // Per DataStax documentation: Without additional configuration the C/C++ driver
        // defaults to using Datacenter-aware load balancing with token-aware routing.
        use_beta_protocol_version: false,
        auth_username: None,
        auth_password: None,
        default_execution_profile_builder,
        execution_profile_map: Default::default(),
        load_balancing_config: Default::default(),
        client_id: None,
        shuffle_contact_points: true,
        client_routes_proxies: Vec::new(),
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_free(cluster: CassOwnedExclusivePtr<CassCluster, CMut>) {
    BoxFFI::free(cluster);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_add_client_routes_proxy(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    connection_id: CassStrNulTerminated<'_>,
) -> CassError {
    let (connection_id, connection_id_length) = unsafe { connection_id.as_len_delimited() };
    unsafe { cass_cluster_add_client_routes_proxy_n(cluster, connection_id, connection_id_length) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_add_client_routes_proxy_n(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    connection_id: CassStrLenDelimited<'_>,
    connection_id_length: CassStrLen,
) -> CassError {
    unsafe { add_client_routes_proxy(cluster, connection_id, connection_id_length, None) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_add_client_routes_proxy_with_hostname_override(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    connection_id: CassStrNulTerminated<'_>,
    hostname_override: CassStrNulTerminated<'_>,
) -> CassError {
    let (connection_id, connection_id_length) = unsafe { connection_id.as_len_delimited() };
    let (hostname_override, hostname_override_length) =
        unsafe { hostname_override.as_len_delimited() };
    unsafe {
        cass_cluster_add_client_routes_proxy_with_hostname_override_n(
            cluster,
            connection_id,
            connection_id_length,
            hostname_override,
            hostname_override_length,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_add_client_routes_proxy_with_hostname_override_n(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    connection_id: CassStrLenDelimited<'_>,
    connection_id_length: CassStrLen,
    hostname_override: CassStrLenDelimited<'_>,
    hostname_override_length: CassStrLen,
) -> CassError {
    // The function name promises an override. So a null or empty one is
    // likely a configuration error, and the user must see it.
    let hostname_override = match unsafe { hostname_override.to_str(hostname_override_length) } {
        Ok("") => {
            tracing::error!("Provided empty Client Routes hostname override!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Ok(hostname_override) => Some(hostname_override.to_owned()),
        Err(PtrToStrError::NullPointer) => {
            tracing::error!("Provided null Client Routes hostname override pointer!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 Client Routes hostname override!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
    };

    unsafe {
        add_client_routes_proxy(
            cluster,
            connection_id,
            connection_id_length,
            hostname_override,
        )
    }
}

/// The shared body of the `cass_cluster_add_client_routes_proxy*` functions.
unsafe fn add_client_routes_proxy(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    connection_id: CassStrLenDelimited<'_>,
    connection_id_length: CassStrLen,
    hostname_override: Option<String>,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_add_client_routes_proxy*!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    // Session::connect rejects this combination too. Reject it here as well,
    // so that the error is reported where the user made it.
    if cluster.session_config.tls_context.is_some() {
        tracing::error!("Client Routes is not supported together with TLS!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    let connection_id = match unsafe { connection_id.to_str(connection_id_length) } {
        Ok("") => {
            tracing::error!("Provided empty Client Routes connection ID!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Ok(connection_id) => connection_id.to_owned(),
        Err(PtrToStrError::NullPointer) => {
            tracing::error!("Provided null Client Routes connection ID pointer!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 Client Routes connection ID!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
    };

    let proxy = ClientRoutesProxy::new_with_connection_id(connection_id);
    let proxy = match hostname_override {
        Some(hostname) => proxy.with_overridden_hostname(hostname),
        None => proxy,
    };
    cluster.client_routes_proxies.push(proxy);
    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_contact_points(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    contact_points: CassStrNulTerminated<'_>,
) -> CassError {
    let (contact_points, contact_points_length) = unsafe { contact_points.as_len_delimited() };
    unsafe { cass_cluster_set_contact_points_n(cluster, contact_points, contact_points_length) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_contact_points_n(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    contact_points: CassStrLenDelimited<'_>,
    contact_points_length: CassStrLen,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_contact_points_n!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match unsafe {
        update_comma_delimited_list(
            &mut cluster.contact_points,
            contact_points,
            contact_points_length,
            // Ignore empty contact points.
            |s| (!s.is_empty()).then(|| s.to_string()),
        )
    } {
        Ok(()) => CassError::CASS_OK,
        Err(err) => err,
    }
}

/// A utility method to parse a comma-delimited list of items,
/// and update the provided vector accordingly.
///
/// If the provided string is null or empty, the list is cleared.
/// Otherwise, string is splitted by a comma, each item is trimmed of
/// whitespace, and passed to the provided `convert` function. Resulting
/// items are then appended to the list.
///
/// `convert` function should filter out invalid items - they will be ignored.
pub(crate) unsafe fn update_comma_delimited_list<T, F>(
    list: &mut Vec<T>,
    item_ptr: CassStrLenDelimited<'_>,
    item_length: CassStrLen,
    convert: F,
) -> Result<(), CassError>
where
    F: Fn(&str) -> Option<T>,
{
    // item_ptr is null if the user provided a null string.
    // null string is equivalent to empty string in this case - it clears the list.
    let item_str = match unsafe { item_ptr.to_str(item_length) } {
        Ok(h) => Some(h),
        Err(PtrToStrError::NullPointer) => None,
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 string representing a comma-delimited list");
            return Err(CassError::CASS_ERROR_LIB_BAD_PARAMS);
        }
    };

    let item_iter = item_str.and_then(|non_null_item_str| {
        // Check for string emptiness **before** splitting and parsing the entries.
        // This is what cpp-driver does.
        // For example, if user provides: "foo,bar,baz" (invalid IP addresses), we don't
        // want to clear the list, but simply ignore bad entries.
        (!non_null_item_str.is_empty()).then(|| {
            non_null_item_str
                .split(',')
                .map(|s| s.trim())
                .filter_map(convert)
        })
    });

    if let Some(item_iter) = item_iter {
        // We should append new entries.
        list.extend(item_iter);
    } else {
        // If the string is empty or null, we should clear the list.
        list.clear();
    }

    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_application_name(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    app_name: CassStrNulTerminated<'_>,
) {
    let (app_name, app_name_len) = unsafe { app_name.as_len_delimited() };
    unsafe { cass_cluster_set_application_name_n(cluster_raw, app_name, app_name_len) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_application_name_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    app_name: CassStrLenDelimited<'_>,
    app_name_len: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_application_name_n!");
        return;
    };
    let app_name = match unsafe { app_name.to_str(app_name_len) } {
        Ok(s) => s.to_string(),
        Err(PtrToStrError::NullPointer) => {
            tracing::error!(
                "Provided null app name pointer to cass_cluster_set_application_name(_n)!"
            );
            return;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 app name to cass_cluster_set_application_name(_n)!");
            return;
        }
    };

    cluster
        .session_config
        .identity
        .set_application_name(app_name)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_application_version(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    app_version: CassStrNulTerminated<'_>,
) {
    let (app_version, app_version_len) = unsafe { app_version.as_len_delimited() };
    unsafe { cass_cluster_set_application_version_n(cluster_raw, app_version, app_version_len) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_application_version_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    app_version: CassStrLenDelimited<'_>,
    app_version_len: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_application_version_n!");
        return;
    };
    let app_version = match unsafe { app_version.to_str(app_version_len) } {
        Ok(s) => s.to_string(),
        Err(PtrToStrError::NullPointer) => {
            tracing::error!(
                "Provided null app version pointer to cass_cluster_set_application_version(_n)!"
            );
            return;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!(
                "Provided non-UTF8 app version to cass_cluster_set_application_version(_n)!"
            );
            return;
        }
    };

    cluster
        .session_config
        .identity
        .set_application_version(app_version);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_client_id(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    client_id: CassUuid,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_client_id!");
        return;
    };

    let client_uuid: uuid::Uuid = client_id.into();
    let client_uuid_str = client_uuid.to_string();

    cluster.client_id = Some(client_uuid);
    cluster
        .session_config
        .identity
        .set_client_id(client_uuid_str)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_use_schema(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_use_schema!");
        return;
    };

    cluster.session_config.fetch_schema_metadata = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_use_randomized_contact_points(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_use_schema!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    cluster.shuffle_contact_points = enabled == cass_true;

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_tcp_nodelay(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_tcp_nodelay!");
        return;
    };

    cluster.session_config.tcp_nodelay = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_tcp_keepalive(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
    delay_secs: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_tcp_keepalive!");
        return;
    };

    let enabled = enabled != 0;
    let tcp_keepalive_interval = enabled.then(|| Duration::from_secs(delay_secs as u64));

    cluster.session_config.tcp_keepalive_interval = tcp_keepalive_interval;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_timestamp_gen(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timestamp_gen_raw: CassBorrowedSharedPtr<CassTimestampGen, CMut>,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_timestamp_gen!");
        return;
    };
    let Some(timestamp_gen) = BoxFFI::as_ref(timestamp_gen_raw) else {
        tracing::error!(
            "Provided null timestamp generator pointer to cass_cluster_set_timestamp_gen!"
        );
        return;
    };

    let rust_timestamp_gen: Option<Arc<dyn TimestampGenerator>> = match timestamp_gen {
        // In rust-driver, `None` is equivalent to using server-side timestamp generator.
        CassTimestampGen::ServerSide => None,
        CassTimestampGen::Monotonic(monotonic_timestamp_generator) => {
            Some(Arc::clone(monotonic_timestamp_generator) as _)
        }
    };

    cluster.session_config.timestamp_generator = rust_timestamp_gen;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_connection_heartbeat_interval(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    interval_secs: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_connection_heartbeat_interval!"
        );
        return;
    };

    let keepalive_interval = (interval_secs > 0).then(|| Duration::from_secs(interval_secs as u64));

    cluster.session_config.keepalive_interval = keepalive_interval;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_connection_idle_timeout(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timeout_secs: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_connection_idle_timeout!"
        );
        return;
    };

    let keepalive_timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs as u64));

    cluster.session_config.keepalive_timeout = keepalive_timeout;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_connect_timeout(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timeout_ms: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_connect_timeout!");
        return;
    };

    cluster.session_config.connect_timeout = Duration::from_millis(timeout_ms.into());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_core_connections_per_host(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    num_connections: c_uint,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_core_connections_per_host!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match NonZeroUsize::new(num_connections as usize) {
        Some(non_zero_conns) => {
            cluster.session_config.connection_pool_size = PoolSize::PerHost(non_zero_conns);
            CassError::CASS_OK
        }
        None => {
            tracing::error!(
                "Provided zero connections to cass_cluster_set_core_connections_per_host!"
            );
            CassError::CASS_ERROR_LIB_BAD_PARAMS
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_core_connections_per_shard(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    num_connections: c_uint,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_core_connections_per_shard!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match NonZeroUsize::new(num_connections as usize) {
        Some(non_zero_conns) => {
            cluster.session_config.connection_pool_size = PoolSize::PerShard(non_zero_conns);
            CassError::CASS_OK
        }
        None => {
            tracing::error!(
                "Provided zero connections to cass_cluster_set_core_connections_per_shard!"
            );
            CassError::CASS_ERROR_LIB_BAD_PARAMS
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_coalesce_delay(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    delay_us: cass_int64_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_coalesce_delay!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    let delay = match delay_us.cmp(&0) {
        std::cmp::Ordering::Less => {
            tracing::error!("Provided negative delay to cass_cluster_set_coalesce_delay!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Greater => match NonZero::new((delay_us / 1000) as u64) {
            Some(non_zero_delay) => Some(WriteCoalescingDelay::Milliseconds(non_zero_delay)),
            // This means that 0 < delay_us < 1000.
            None => Some(WriteCoalescingDelay::SmallNondeterministic),
        },
    };

    match delay {
        Some(d) => {
            cluster.session_config.enable_write_coalescing = true;
            cluster.session_config.write_coalescing_delay = d;
        }
        None => cluster.session_config.enable_write_coalescing = false,
    }

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_request_timeout(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timeout_ms: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_request_timeout!");
        return;
    };

    exec_profile_builder_modify(&mut cluster.default_execution_profile_builder, |builder| {
        // 0 -> no timeout
        builder.request_timeout((timeout_ms > 0).then(|| Duration::from_millis(timeout_ms.into())))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_resolve_timeout(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timeout_ms: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_resolve_timeout!");
        return;
    };

    // This matches cpp-driver behavior, as it also disables the timeout if value is 0.
    cluster.session_config.hostname_resolution_timeout =
        (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms.into()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_max_schema_wait_time(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    wait_time_ms: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_max_schema_wait_time!");
        return;
    };

    cluster.session_config.schema_agreement_timeout = Duration::from_millis(wait_time_ms.into());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_schema_agreement_interval(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    interval_ms: c_uint,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_schema_agreement_interval!"
        );
        return;
    };

    cluster.session_config.schema_agreement_interval = Duration::from_millis(interval_ms.into());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_port(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    port: c_int,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_port!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };
    let Ok(port): Result<u16, _> = port.try_into() else {
        tracing::error!("Provided invalid port number to cass_cluster_set_port!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    cluster.port = port;
    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_local_address(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    ip: CassStrNulTerminated<'_>,
) -> CassError {
    let (ip, ip_length) = unsafe { ip.as_len_delimited() };
    unsafe { cass_cluster_set_local_address_n(cluster_raw, ip, ip_length) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_local_address_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    ip: CassStrLenDelimited<'_>,
    ip_length: CassStrLen,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_local_address_n!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    // Semantics from cpp-driver - if pointer is null or length is 0, use the
    // arbitrary address (INADDR_ANY, or in6addr_any).
    let local_addr: Option<IpAddr> = if ip_length.is_empty() {
        None
    } else {
        // SAFETY: We assume that user provides valid pointer and length.
        match unsafe { ip.to_str(ip_length) } {
            Ok(ip_str) => match IpAddr::from_str(ip_str) {
                Ok(addr) => Some(addr),
                Err(err) => {
                    tracing::error!("Failed to parse ip address <{}>: {}", ip_str, err);
                    return CassError::CASS_ERROR_LIB_BAD_PARAMS;
                }
            },
            Err(PtrToStrError::NullPointer) => None,
            Err(PtrToStrError::InvalidUtf8(_)) => {
                tracing::error!("Provided non-UTF8 ip string to cass_cluster_set_local_address_n!");
                return CassError::CASS_ERROR_LIB_BAD_PARAMS;
            }
        }
    };

    cluster.session_config.local_ip_address = local_addr;

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_local_port_range(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    lo: c_int,
    hi: c_int,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_local_port_range!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    fn compute_range_from_raw(lo: i32, hi: i32) -> Result<ShardAwarePortRange, CassError> {
        let start: u16 = lo
            .try_into()
            .map_err(|_| CassError::CASS_ERROR_LIB_BAD_PARAMS)?;
        // In cpp-driver, the `hi` is exluded from the port range.
        // In rust-driver, OTOH, we include the upper bound of the range - thus -1.
        let end: u16 = hi
            .checked_sub(1)
            .ok_or(CassError::CASS_ERROR_LIB_BAD_PARAMS)?
            .try_into()
            .map_err(|_| CassError::CASS_ERROR_LIB_BAD_PARAMS)?;

        // Further validation is performed by the constructor.
        ShardAwarePortRange::new(start..=end).map_err(|_| CassError::CASS_ERROR_LIB_BAD_PARAMS)
    }

    let range: ShardAwarePortRange = match compute_range_from_raw(lo, hi) {
        Ok(range) => range,
        Err(cass_error) => {
            // Let's use the error message from cpp-driver.
            tracing::error!("Invalid local port range. Expected: 1024 < lo <= hi < 65536.");
            return cass_error;
        }
    };

    cluster.session_config.shard_aware_local_port_range = range;

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_credentials(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    username: CassStrNulTerminated<'_>,
    password: CassStrNulTerminated<'_>,
) {
    let (username, username_length) = unsafe { username.as_len_delimited() };
    let (password, password_length) = unsafe { password.as_len_delimited() };
    unsafe {
        cass_cluster_set_credentials_n(
            cluster,
            username,
            username_length,
            password,
            password_length,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_credentials_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    username_raw: CassStrLenDelimited<'_>,
    username_length: CassStrLen,
    password_raw: CassStrLenDelimited<'_>,
    password_length: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_credentials_n!");
        return;
    };
    let username = match unsafe { username_raw.to_str(username_length) } {
        Ok(s) => s,
        Err(PtrToStrError::NullPointer) => {
            tracing::error!("Provided null username pointer to cass_cluster_set_credentials(_n)!");
            return;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 username to cass_cluster_set_credentials(_n)!");
            return;
        }
    };
    let password = match unsafe { password_raw.to_str(password_length) } {
        Ok(s) => s,
        Err(PtrToStrError::NullPointer) => {
            tracing::error!("Provided null password pointer to cass_cluster_set_credentials(_n)!");
            return;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!("Provided non-UTF8 password to cass_cluster_set_credentials(_n)!");
            return;
        }
    };

    cluster.auth_username = Some(username.to_string());
    cluster.auth_password = Some(password.to_string());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_load_balance_round_robin(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_load_balance_round_robin!"
        );
        return;
    };

    cluster.load_balancing_config.load_balancing_kind = Some(LoadBalancingKind::RoundRobin);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_load_balance_dc_aware(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    local_dc: CassStrNulTerminated<'_>,
    used_hosts_per_remote_dc: c_uint,
    allow_remote_dcs_for_local_cl: cass_bool_t,
) -> CassError {
    let (local_dc, local_dc_length) = unsafe { local_dc.as_len_delimited() };
    unsafe {
        cass_cluster_set_load_balance_dc_aware_n(
            cluster,
            local_dc,
            local_dc_length,
            used_hosts_per_remote_dc,
            allow_remote_dcs_for_local_cl,
        )
    }
}

pub(crate) unsafe fn set_load_balance_dc_aware_n(
    load_balancing_config: &mut LoadBalancingConfig,
    local_dc_raw: CassStrLenDelimited<'_>,
    local_dc_length: CassStrLen,
    used_hosts_per_remote_dc: c_uint,
    allow_remote_dcs_for_local_cl: cass_bool_t,
) -> CassError {
    let local_dc = match unsafe { local_dc_raw.to_str(local_dc_length) } {
        Ok(dc) => dc,
        Err(PtrToStrError::NullPointer) => {
            tracing::error!("Provided null local DC name to cass_*_set_load_balance_dc_aware(_n)!");
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!(
                "Provided non-UTF8 local DC name to cass_*_set_load_balance_dc_aware(_n)!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
    };

    if local_dc_length.is_empty() {
        tracing::error!("Provided empty local DC name to cass_*_set_load_balance_dc_aware(_n)!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    let permit_dc_failover = if used_hosts_per_remote_dc > 0 {
        // TODO: update cassandra.h documentation to reflect this behaviour.
        tracing::warn!(
            "cass_*_set_load_balance_dc_aware(_n): `used_hosts_per_remote_dc` parameter is only partially \
            supported in the driver: `0` is supported correctly, and any value `>0` has the semantics of \"+inf\", \
            which means no limit on the number of hosts per remote DC. This is different from the original cpp-driver! \
            To clarify, you can understand this parameter as \"permit_dc_failover\", with `0` being `false` and `>0` \
            being `true`."
        );
        true
    } else {
        false
    };

    let allow_remote_dcs_for_local_cl = allow_remote_dcs_for_local_cl != 0;

    load_balancing_config.load_balancing_kind = Some(LoadBalancingKind::DcAware {
        local_dc: local_dc.to_owned(),
        permit_dc_failover,
        allow_remote_dcs_for_local_cl,
    });
    load_balancing_config.filtering.dc_restriction = if permit_dc_failover {
        DcRestriction::None
    } else {
        DcRestriction::Local(local_dc.to_owned())
    };

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_load_balance_dc_aware_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    local_dc_raw: CassStrLenDelimited<'_>,
    local_dc_length: CassStrLen,
    used_hosts_per_remote_dc: c_uint,
    allow_remote_dcs_for_local_cl: cass_bool_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_load_balance_dc_aware_n!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    unsafe {
        set_load_balance_dc_aware_n(
            &mut cluster.load_balancing_config,
            local_dc_raw,
            local_dc_length,
            used_hosts_per_remote_dc,
            allow_remote_dcs_for_local_cl,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_load_balance_rack_aware(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    local_dc_raw: CassStrNulTerminated<'_>,
    local_rack_raw: CassStrNulTerminated<'_>,
) -> CassError {
    let (local_dc, local_dc_length) = unsafe { local_dc_raw.as_len_delimited() };
    let (local_rack, local_rack_length) = unsafe { local_rack_raw.as_len_delimited() };
    unsafe {
        cass_cluster_set_load_balance_rack_aware_n(
            cluster_raw,
            local_dc,
            local_dc_length,
            local_rack,
            local_rack_length,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_load_balance_rack_aware_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    local_dc_raw: CassStrLenDelimited<'_>,
    local_dc_length: CassStrLen,
    local_rack_raw: CassStrLenDelimited<'_>,
    local_rack_length: CassStrLen,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_load_balance_rack_aware_n!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    unsafe {
        set_load_balance_rack_aware_n(
            &mut cluster.load_balancing_config,
            local_dc_raw,
            local_dc_length,
            local_rack_raw,
            local_rack_length,
        )
    }
}

pub(crate) unsafe fn set_load_balance_rack_aware_n(
    load_balancing_config: &mut LoadBalancingConfig,
    local_dc_raw: CassStrLenDelimited<'_>,
    local_dc_length: CassStrLen,
    local_rack_raw: CassStrLenDelimited<'_>,
    local_rack_length: CassStrLen,
) -> CassError {
    let (local_dc, local_rack) = match (unsafe { local_dc_raw.to_str(local_dc_length) }, unsafe {
        local_rack_raw.to_str(local_rack_length)
    }) {
        (Ok(local_dc_str), Ok(local_rack_str))
            if !local_dc_length.is_empty() && !local_rack_length.is_empty() =>
        {
            (local_dc_str.to_owned(), local_rack_str.to_owned())
        }
        // One of them either is a null pointer, is an empty string or is not a proper UTF-8.
        _ => {
            tracing::error!(
                "Provided local_dc or local_rack that is null, empty or non-UTF-8 to cass_*_set_load_balance_rack_aware(_n)!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
    };

    load_balancing_config.load_balancing_kind = Some(LoadBalancingKind::RackAware {
        local_dc,
        local_rack,
    });

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_use_beta_protocol_version(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enable: cass_bool_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_use_beta_protocol_version!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    cluster.use_beta_protocol_version = enable == cass_true;

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_protocol_version(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    protocol_version: c_int,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_protocol_version!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    if protocol_version == 4 && !cluster.use_beta_protocol_version {
        // Rust Driver supports only protocol version 4
        CassError::CASS_OK
    } else {
        tracing::error!(
            "Provided unsupported protocol version to cass_cluster_set_protocol_version! The only supported version is 4."
        );
        CassError::CASS_ERROR_LIB_BAD_PARAMS
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_constant_speculative_execution_policy(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    constant_delay_ms: cass_int64_t,
    max_speculative_executions: c_int,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_constant_speculative_execution_policy!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    if constant_delay_ms < 0 || max_speculative_executions < 0 {
        tracing::error!(
            "Provided negative parameters to cass_cluster_set_constant_speculative_execution_policy!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    let policy = SimpleSpeculativeExecutionPolicy {
        max_retry_count: max_speculative_executions as usize,
        retry_interval: Duration::from_millis(constant_delay_ms as u64),
    };

    exec_profile_builder_modify(&mut cluster.default_execution_profile_builder, |builder| {
        builder.speculative_execution_policy(Some(Arc::new(policy)))
    });

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_no_speculative_execution_policy(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_no_speculative_execution_policy!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    exec_profile_builder_modify(&mut cluster.default_execution_profile_builder, |builder| {
        builder.speculative_execution_policy(None)
    });

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_token_aware_routing(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_token_aware_routing!");
        return;
    };

    cluster.load_balancing_config.token_awareness_enabled = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_token_aware_routing_shuffle_replicas(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_token_aware_routing_shuffle_replicas!"
        );
        return;
    };

    cluster
        .load_balancing_config
        .token_aware_shuffling_replicas_enabled = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_retry_policy(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    cass_retry_policy: CassBorrowedSharedPtr<CassRetryPolicy, CMut>,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_retry_policy!");
        return;
    };

    let maybe_unset_cass_retry_policy = ArcFFI::as_ref(cass_retry_policy);
    let MaybeUnsetConfig::Set(retry_policy): MaybeUnsetConfig<_, Arc<dyn RetryPolicy>> =
        MaybeUnsetConfig::from_c_value_infallible(maybe_unset_cass_retry_policy)
    else {
        tracing::error!("Provided null retry policy pointer to cass_cluster_set_retry_policy!");
        return;
    };

    exec_profile_builder_modify(&mut cluster.default_execution_profile_builder, |builder| {
        builder.retry_policy(retry_policy)
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_ssl(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    ssl: CassBorrowedSharedPtr<CassSsl, CMut>,
) {
    let Some(cluster_from_raw) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_ssl!");
        return;
    };
    let Some(cass_ssl) = ArcFFI::as_ref(ssl) else {
        tracing::error!("Provided null ssl pointer to cass_cluster_set_ssl!");
        return;
    };

    let ssl_context_builder = unsafe { SslContextBuilder::from_ptr(cass_ssl.ssl_context) };
    // Reference count is increased as tokio_openssl will try to free `ssl_context` when calling `SSL_free`.
    unsafe { SSL_CTX_up_ref(cass_ssl.ssl_context) };

    // This function cannot return an error. Session::connect rejects the
    // configuration later.
    if !cluster_from_raw.client_routes_proxies.is_empty() {
        tracing::error!(
            "TLS is not supported together with Client Routes! The session connection will fail."
        );
    }

    cluster_from_raw.session_config.tls_context = Some(ssl_context_builder.build().into());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_compression(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    compression_type: CassCompressionType,
) {
    let Some(cluster_from_raw) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_compression!");
        return;
    };

    let compression = match compression_type {
        CassCompressionType::CASS_COMPRESSION_LZ4 => Some(Compression::Lz4),
        CassCompressionType::CASS_COMPRESSION_SNAPPY => Some(Compression::Snappy),
        CassCompressionType::CASS_COMPRESSION_NONE => None,
        _ => None,
    };

    cluster_from_raw.session_config.compression = compression;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_latency_aware_routing(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_latency_aware_routing!");
        return;
    };

    cluster.load_balancing_config.latency_awareness_enabled = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_latency_aware_routing_settings(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    exclusion_threshold: cass_double_t,
    scale_ms: cass_uint64_t,
    retry_period_ms: cass_uint64_t,
    update_rate_ms: cass_uint64_t,
    min_measured: cass_uint64_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_latency_aware_routing_settings!"
        );
        return;
    };

    cluster.load_balancing_config.latency_awareness_builder = LatencyAwarenessBuilder::new()
        .exclusion_threshold(exclusion_threshold)
        .scale(Duration::from_millis(scale_ms))
        .retry_period(Duration::from_millis(retry_period_ms))
        .update_rate(Duration::from_millis(update_rate_ms))
        .minimum_measurements(min_measured as usize);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_whitelist_filtering(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    hosts: CassStrNulTerminated<'_>,
) {
    let (hosts, hosts_size) = unsafe { hosts.as_len_delimited() };
    unsafe { cass_cluster_set_whitelist_filtering_n(cluster_raw, hosts, hosts_size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_whitelist_filtering_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    hosts: CassStrLenDelimited<'_>,
    hosts_size: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_whitelist_filtering_n!");
        return;
    };

    unsafe {
        // Ignore the result - for some reason cluster methods do not return CassError,
        // while exec profile methods do.
        let _ = update_comma_delimited_list(
            &mut cluster.load_balancing_config.filtering.whitelist_hosts,
            hosts,
            hosts_size,
            |s| match IpAddr::from_str(s) {
                Ok(ip) => Some(ip),
                Err(err) => {
                    tracing::error!("Failed to parse ip address <{}>: {}", s, err);
                    None
                }
            },
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_blacklist_filtering(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    hosts: CassStrNulTerminated<'_>,
) {
    let (hosts, hosts_size) = unsafe { hosts.as_len_delimited() };
    unsafe { cass_cluster_set_blacklist_filtering_n(cluster_raw, hosts, hosts_size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_blacklist_filtering_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    hosts: CassStrLenDelimited<'_>,
    hosts_size: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_blacklist_filtering_n!");
        return;
    };

    unsafe {
        let _ = update_comma_delimited_list(
            &mut cluster.load_balancing_config.filtering.blacklist_hosts,
            hosts,
            hosts_size,
            |s| match IpAddr::from_str(s) {
                Ok(ip) => Some(ip),
                Err(err) => {
                    tracing::error!("Failed to parse ip address <{}>: {}", s, err);
                    None
                }
            },
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_whitelist_dc_filtering(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    dcs: CassStrNulTerminated<'_>,
) {
    let (dcs, dcs_size) = unsafe { dcs.as_len_delimited() };
    unsafe { cass_cluster_set_whitelist_dc_filtering_n(cluster_raw, dcs, dcs_size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_whitelist_dc_filtering_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    dcs: CassStrLenDelimited<'_>,
    dcs_size: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_whitelist_dc_filtering!"
        );
        return;
    };

    unsafe {
        let _ = update_comma_delimited_list(
            &mut cluster.load_balancing_config.filtering.whitelist_dc,
            dcs,
            dcs_size,
            // Filter out empty dcs.
            |s| (!s.is_empty()).then(|| s.to_owned()),
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_blacklist_dc_filtering(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    dcs: CassStrNulTerminated<'_>,
) {
    let (dcs, dcs_size) = unsafe { dcs.as_len_delimited() };
    unsafe { cass_cluster_set_blacklist_dc_filtering_n(cluster_raw, dcs, dcs_size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_blacklist_dc_filtering_n(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    dcs: CassStrLenDelimited<'_>,
    dcs_size: CassStrLen,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_blacklist_dc_filtering_n!"
        );
        return;
    };

    unsafe {
        let _ = update_comma_delimited_list(
            &mut cluster.load_balancing_config.filtering.blacklist_dc,
            dcs,
            dcs_size,
            // Filter out empty dcs.
            |s| (!s.is_empty()).then(|| s.to_owned()),
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_consistency(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    consistency: CassConsistency,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_consistency!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    let Ok(maybe_set_consistency) = MaybeUnsetConfig::<_, Consistency>::from_c_value(consistency)
    else {
        // Invalid consistency value provided.
        tracing::error!("Provided invalid consistency value to cass_cluster_set_consistency!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match maybe_set_consistency {
        MaybeUnsetConfig::Unset(_) => {
            // `CASS_CONSISTENCY_UNKNOWN` is not supported in the cluster settings.
            tracing::error!(
                "CASS_CONSISTENCY_UNKNOWN is not supported in cass_cluster_set_consistency!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        MaybeUnsetConfig::Set(consistency) => {
            exec_profile_builder_modify(
                &mut cluster.default_execution_profile_builder,
                |builder| builder.consistency(consistency),
            );
        }
    }

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_serial_consistency(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    serial_consistency: CassConsistency,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_serial_consistency!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    let Ok(maybe_set_serial_consistency) =
        MaybeUnsetConfig::<_, Option<SerialConsistency>>::from_c_value(serial_consistency)
    else {
        // Invalid serial consistency value provided.
        tracing::error!(
            "Provided invalid serial consistency value to cass_cluster_set_serial_consistency!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match maybe_set_serial_consistency {
        MaybeUnsetConfig::Unset(_) => {
            // `CASS_CONSISTENCY_UNKNOWN` is not supported in the cluster settings.
            tracing::error!(
                "CASS_CONSISTENCY_UNKNOWN is not supported in cass_cluster_set_serial_consistency!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        MaybeUnsetConfig::Set(serial_consistency) => {
            exec_profile_builder_modify(
                &mut cluster.default_execution_profile_builder,
                |builder| builder.serial_consistency(serial_consistency),
            );
        }
    }

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_execution_profile(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    name: CassStrNulTerminated<'_>,
    profile: CassBorrowedExclusivePtr<CassExecProfile, CMut>,
) -> CassError {
    let (name, name_length) = unsafe { name.as_len_delimited() };
    unsafe { cass_cluster_set_execution_profile_n(cluster, name, name_length, profile) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_execution_profile_n(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    name: CassStrLenDelimited<'_>,
    name_length: CassStrLen,
    profile: CassBorrowedExclusivePtr<CassExecProfile, CMut>,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_execution_profile(_n)!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    let Some(profile) = BoxFFI::as_ref(profile) else {
        tracing::error!("Provided null profile pointer to cass_cluster_set_execution_profile(_n)!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    let name = match unsafe { name.to_str(name_length) } {
        Ok(name) => match name.to_owned().try_into() {
            Ok(name) => name,
            Err(EmptyProfileName) => {
                tracing::error!(
                    "Provided empty profile name to cass_cluster_set_execution_profile(_n)!"
                );
                return CassError::CASS_ERROR_LIB_BAD_PARAMS;
            }
        },
        Err(PtrToStrError::NullPointer) => {
            tracing::error!(
                "Provided null profile name to cass_cluster_set_execution_profile(_n)!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
        Err(PtrToStrError::InvalidUtf8(_)) => {
            tracing::error!(
                "Provided non-UTF8 profile name to cass_cluster_set_execution_profile(_n)!"
            );
            return CassError::CASS_ERROR_LIB_BAD_PARAMS;
        }
    };

    cluster.execution_profile_map.insert(name, profile.clone());

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_reconnect_wait_time(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    wait_time_ms: c_uint,
) {
    unsafe { cass_cluster_set_constant_reconnect(cluster_raw, wait_time_ms.into()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_constant_reconnect(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    wait_time_ms: cass_uint64_t,
) {
    // This function can't return an error. I don't see anything better to do here than just return.
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_constant_reconnect!");
        return;
    };

    cluster.session_config.reconnect_policy = Arc::new(ConstantReconnectPolicy::new(
        Duration::from_millis(wait_time_ms),
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_exponential_reconnect(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    base_delay_ms: cass_uint64_t,
    max_delay_ms: cass_uint64_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_exponential_reconnect!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    if base_delay_ms <= 1 {
        tracing::error!("Base delay must be greater than 1");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    if max_delay_ms <= 1 {
        tracing::error!("Max delay must be greater than 1");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    if max_delay_ms < base_delay_ms {
        tracing::error!("Max delay cannot be less than base delay");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    }

    cluster.session_config.reconnect_policy =
        Arc::new(ExponentialReconnectPolicy::new().with_backoff_limits(
            Duration::from_millis(base_delay_ms),
            Duration::from_millis(max_delay_ms),
        ));

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_num_threads_io(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    num_threads: cass_uint32_t,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!("Provided null cluster pointer to cass_cluster_set_num_threads_io!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    cluster.num_threads_io = Some(num_threads as usize);

    CassError::CASS_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_metadata_request_serverside_timeout(
    cluster: CassBorrowedExclusivePtr<CassCluster, CMut>,
    timeout_ms: cass_duration_t,
) {
    let Some(cluster_from_raw) = BoxFFI::as_mut_ref(cluster) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_metadata_request_serverside_timeout!"
        );
        return;
    };

    let metadata_request_timeout = (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms));

    cluster_from_raw
        .session_config
        .metadata_request_serverside_timeout = metadata_request_timeout;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_driver_config_reporting(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    enabled: cass_bool_t,
) {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_driver_config_reporting!"
        );
        return;
    };

    cluster.session_config.driver_config_reporting = enabled != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_cluster_set_host_listener_callback(
    cluster_raw: CassBorrowedExclusivePtr<CassCluster, CMut>,
    callback: CassHostListenerCallback,
    data: *mut c_void,
) -> CassError {
    let Some(cluster) = BoxFFI::as_mut_ref(cluster_raw) else {
        tracing::error!(
            "Provided null cluster pointer to cass_cluster_set_host_listener_callback!"
        );
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    cluster.session_config.host_listener = callback
        .map(|cb| Arc::new(CCallbackBasedHostListener::new(cb, data)) as Arc<dyn HostListener>);

    CassError::CASS_OK
}

#[cfg(test)]
mod tests {
    use crate::testing::utils::{assert_cass_error_eq, setup_tracing};

    use super::*;
    use crate::{
        argconv::{CassStrLen, CassStrLenDelimited, make_c_str},
        cass_error::CassError,
        exec_profile::{cass_execution_profile_free, cass_execution_profile_new},
        future::{cass_future_error_code, cass_future_free},
        session::{cass_session_connect, cass_session_free, cass_session_new},
        ssl::{cass_ssl_free, cass_ssl_new},
    };
    use assert_matches::assert_matches;
    use scylla::cluster::KnownNode;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::{
        collections::HashSet,
        convert::{TryFrom, TryInto},
        os::raw::c_char,
    };

    /// Guards the application default change while preserving explicit cluster settings.
    ///
    /// Builds cluster and profile configuration locally, without connecting to a database.
    /// A fresh cluster and an unset named profile must use LOCAL_QUORUM and LOCAL_SERIAL.
    /// Explicit cluster overrides to LOCAL_ONE and SERIAL must survive session building.
    /// An unset named profile built from that overridden cluster must retain LOCAL_QUORUM
    /// and inherit SERIAL, matching the existing profile behavior.
    #[tokio::test]
    async fn test_default_and_overridden_consistency() {
        unsafe {
            let mut cluster_raw = cass_cluster_new();
            let profile = BoxFFI::from_ptr(cass_execution_profile_new()).unwrap();

            let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
            let session_config = cluster.build_session_config().await;
            let default_profile = session_config.default_execution_profile_handle.to_profile();
            let named_profile = profile.clone().build(&default_profile).await;

            // Explicit settings must survive building the session's default profile.
            let set_consistency_result = cass_cluster_set_consistency(
                cluster_raw.borrow_mut(),
                CassConsistency::CASS_CONSISTENCY_LOCAL_ONE,
            );
            let set_serial_consistency_result = cass_cluster_set_serial_consistency(
                cluster_raw.borrow_mut(),
                CassConsistency::CASS_CONSISTENCY_SERIAL,
            );
            let cluster = BoxFFI::from_ptr(cluster_raw).unwrap();
            let session_config = cluster.build_session_config().await;
            let overridden_profile = session_config.default_execution_profile_handle.to_profile();
            let inherited_profile = profile.clone().build(&overridden_profile).await;

            assert_eq!(default_profile.get_consistency(), Consistency::LocalQuorum);
            assert_eq!(
                default_profile.get_serial_consistency(),
                Some(SerialConsistency::LocalSerial)
            );
            assert_eq!(named_profile.get_consistency(), Consistency::LocalQuorum);
            assert_eq!(
                named_profile.get_serial_consistency(),
                Some(SerialConsistency::LocalSerial)
            );
            assert_cass_error_eq!(set_consistency_result, CassError::CASS_OK);
            assert_cass_error_eq!(set_serial_consistency_result, CassError::CASS_OK);
            assert_eq!(overridden_profile.get_consistency(), Consistency::LocalOne);
            assert_eq!(
                overridden_profile.get_serial_consistency(),
                Some(SerialConsistency::Serial)
            );

            // Named profiles retain their regular default and inherit serial consistency.
            assert_eq!(
                inherited_profile.get_consistency(),
                Consistency::LocalQuorum
            );
            assert_eq!(
                inherited_profile.get_serial_consistency(),
                Some(SerialConsistency::Serial)
            );
        }
    }

    /// Builds the SessionConfig that cass_session_connect would use.
    async fn built_session_config(
        cluster_raw: &CassOwnedExclusivePtr<CassCluster, CMut>,
    ) -> SessionConfig {
        BoxFFI::as_ref(cluster_raw.borrow())
            .unwrap()
            .build_session_config()
            .await
    }

    #[tokio::test]
    async fn test_client_routes_proxy_configuration() {
        setup_tracing();

        unsafe {
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy(
                    BoxFFI::null_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    BoxFFI::null_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                    CassStrNulTerminated::from_cstr(c"proxy.example"),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );

            let mut cluster_raw = cass_cluster_new();
            let session_config = built_session_config(&cluster_raw).await;
            assert!(session_config.client_routes_config.is_none());
            assert!(!session_config.disallow_shard_aware_port);

            let invalid_utf8_connection_id = [0xff, 0];
            let invalid_connection_ids: [*const c_char; 3] = [
                std::ptr::null(),
                c"".as_ptr(),
                invalid_utf8_connection_id.as_ptr().cast(),
            ];
            for invalid_connection_id in invalid_connection_ids {
                assert_cass_error_eq!(
                    cass_cluster_add_client_routes_proxy(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_raw(invalid_connection_id),
                    ),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
                assert_cass_error_eq!(
                    cass_cluster_add_client_routes_proxy_with_hostname_override(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_raw(invalid_connection_id),
                        CassStrNulTerminated::from_cstr(c"proxy.example"),
                    ),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }
            assert!(
                BoxFFI::as_ref(cluster_raw.borrow())
                    .unwrap()
                    .client_routes_proxies
                    .is_empty()
            );

            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-1"),
                ),
                CassError::CASS_OK
            );

            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_n(
                    cluster_raw.borrow_mut(),
                    CassStrLenDelimited::from_raw(b"connection-2-ignored".as_ptr().cast()),
                    CassStrLen::from_raw("connection-2".len().try_into().unwrap()),
                ),
                CassError::CASS_OK
            );

            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-3"),
                    CassStrNulTerminated::from_cstr(c"192.0.2.10"),
                ),
                CassError::CASS_OK
            );

            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override_n(
                    cluster_raw.borrow_mut(),
                    CassStrLenDelimited::from_raw(b"connection-4-ignored".as_ptr().cast()),
                    CassStrLen::from_raw("connection-4".len().try_into().unwrap()),
                    CassStrLenDelimited::from_raw(b"proxy.example-ignored".as_ptr().cast()),
                    CassStrLen::from_raw("proxy.example".len().try_into().unwrap()),
                ),
                CassError::CASS_OK
            );

            // ClientRoutesConfig has no PartialEq and no getters, so compare the Debug output.
            let expected_config = ClientRoutesConfig::new(vec![
                ClientRoutesProxy::new_with_connection_id("connection-1".to_owned()),
                ClientRoutesProxy::new_with_connection_id("connection-2".to_owned()),
                ClientRoutesProxy::new_with_connection_id("connection-3".to_owned())
                    .with_overridden_hostname("192.0.2.10".to_owned()),
                ClientRoutesProxy::new_with_connection_id("connection-4".to_owned())
                    .with_overridden_hostname("proxy.example".to_owned()),
            ])
            .unwrap();
            let session_config = built_session_config(&cluster_raw).await;
            assert_eq!(
                format!("{:?}", session_config.client_routes_config),
                format!("{:?}", Some(expected_config))
            );
            assert!(!session_config.disallow_shard_aware_port);

            // The override functions need an override.
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-7"),
                    CassStrNulTerminated::from_raw(std::ptr::null()),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-7"),
                    CassStrNulTerminated::from_cstr(c""),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override_n(
                    cluster_raw.borrow_mut(),
                    CassStrLenDelimited::from_raw(b"connection-7".as_ptr().cast()),
                    CassStrLen::from_raw("connection-7".len().try_into().unwrap()),
                    CassStrLenDelimited::null(),
                    CassStrLen::from_raw(0),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );

            let invalid_utf8 = [0xff];
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override_n(
                    cluster_raw.borrow_mut(),
                    CassStrLenDelimited::from_raw(b"connection-7".as_ptr().cast()),
                    CassStrLen::from_raw("connection-7".len().try_into().unwrap()),
                    CassStrLenDelimited::from_raw(invalid_utf8.as_ptr().cast()),
                    CassStrLen::from_raw(1),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override_n(
                    cluster_raw.borrow_mut(),
                    CassStrLenDelimited::from_raw(b"connection-7".as_ptr().cast()),
                    CassStrLen::from_raw("connection-7".len().try_into().unwrap()),
                    CassStrLenDelimited::null(),
                    CassStrLen::from_raw(1),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_eq!(
                BoxFFI::as_ref(cluster_raw.borrow())
                    .unwrap()
                    .client_routes_proxies
                    .len(),
                4
            );

            cass_cluster_free(cluster_raw);
        }
    }

    #[tokio::test]
    async fn test_client_routes_preserves_common_session_configuration() {
        setup_tracing();

        unsafe {
            let mut cluster_raw = cass_cluster_new();
            assert_cass_error_eq!(
                cass_cluster_set_contact_points(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"seed.example"),
                ),
                CassError::CASS_OK
            );
            cass_cluster_set_port(cluster_raw.borrow_mut(), 19042);
            cass_cluster_set_connect_timeout(cluster_raw.borrow_mut(), 1234);
            cass_cluster_set_tcp_nodelay(cluster_raw.borrow_mut(), cass_false);
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                    CassStrNulTerminated::from_cstr(c"proxy.example"),
                ),
                CassError::CASS_OK
            );

            let config = built_session_config(&cluster_raw).await;

            assert_eq!(
                config.known_nodes,
                [KnownNode::Hostname("seed.example:19042".to_owned())]
            );
            assert_eq!(config.connect_timeout, Duration::from_millis(1234));
            assert!(!config.tcp_nodelay);
            assert!(config.client_routes_config.is_some());
            assert!(!config.disallow_shard_aware_port);

            cass_cluster_free(cluster_raw);
        }
    }

    #[tokio::test]
    async fn test_client_routes_proxy_rejected_when_tls_is_set() {
        setup_tracing();

        unsafe {
            let mut cluster_raw = cass_cluster_new();
            let ssl = cass_ssl_new();
            cass_cluster_set_ssl(cluster_raw.borrow_mut(), ssl.borrow());

            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy_with_hostname_override(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                    CassStrNulTerminated::from_cstr(c"proxy.example"),
                ),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );

            let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
            assert!(cluster.client_routes_proxies.is_empty());
            assert!(
                built_session_config(&cluster_raw)
                    .await
                    .client_routes_config
                    .is_none()
            );

            cass_ssl_free(ssl);
            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    fn test_client_routes_rejects_tls_when_connecting() {
        setup_tracing();

        unsafe {
            let mut cluster_raw = cass_cluster_new();
            assert_cass_error_eq!(
                cass_cluster_set_contact_points(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"seed.example"),
                ),
                CassError::CASS_OK
            );
            assert_cass_error_eq!(
                cass_cluster_add_client_routes_proxy(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"connection-id"),
                ),
                CassError::CASS_OK
            );
            let ssl = cass_ssl_new();
            cass_cluster_set_ssl(cluster_raw.borrow_mut(), ssl.borrow());

            let session_raw = cass_session_new();
            let connect_future =
                cass_session_connect(session_raw.borrow(), cluster_raw.borrow().into_c_const());
            assert_cass_error_eq!(
                cass_future_error_code(connect_future.borrow()),
                CassError::CASS_ERROR_LIB_BAD_PARAMS
            );

            cass_future_free(connect_future);
            cass_session_free(session_raw);
            cass_ssl_free(ssl);
            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    fn test_local_ip_address() {
        unsafe {
            let mut cluster_raw = cass_cluster_new();

            // Check default address
            {
                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.local_ip_address.is_none());
            }

            // null ip pointer
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_raw(std::ptr::null())
                    ),
                    CassError::CASS_OK
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.local_ip_address.is_none());
            }

            // empty string
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_cstr(c"")
                    ),
                    CassError::CASS_OK
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.local_ip_address.is_none());
            }

            // valid ipv4 address
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_cstr(c"1.2.3.4")
                    ),
                    CassError::CASS_OK
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster.session_config.local_ip_address,
                    Some(Ipv4Addr::new(1, 2, 3, 4).into())
                );
            }

            // valid ipv6 address
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_cstr(c"2001:db8::8a2e:370:7334")
                    ),
                    CassError::CASS_OK
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster.session_config.local_ip_address,
                    Some(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0x8a2e, 0x0370, 0x7334,).into())
                );
            }

            // non-numeric address
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_cstr(c"foo")
                    ),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // non-valid-utf8 slice
            {
                let non_utf8_slice: &[u8] = &[0xF0, 0x28, 0x8C, 0x28, 0x00];
                assert_cass_error_eq!(
                    cass_cluster_set_local_address(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_raw(non_utf8_slice.as_ptr() as *const c_char)
                    ),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    fn test_local_port_range() {
        // TODO: Currently no way to compare the `ShardAwarePortRange`. Either implement `PartialEq`
        // or expose a getter for underlying range on rust-driver side. We can test the validation, though.

        unsafe {
            let mut cluster_raw = cass_cluster_new();

            // negative value
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), -1, 1025),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // start (inclusive) == end (exclusive)
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 5555, 5555),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // start == end - 1
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 5556, 5556),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // start > end
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 5556, 5555),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // 0 <= start,end < 1024
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 1, 3),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // end is i32::MIN - check that does not panic due to overflow
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 5555, i32::MIN),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // some valid port range
            {
                assert_cass_error_eq!(
                    cass_cluster_set_local_port_range(cluster_raw.borrow_mut(), 5555, 5557),
                    CassError::CASS_OK
                );
            }

            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    #[ntest::timeout(100)]
    fn test_coalescing_delay() {
        #[derive(Debug)]
        struct DelayEqWrapper<'a>(&'a WriteCoalescingDelay);
        impl PartialEq for DelayEqWrapper<'_> {
            fn eq(&self, other: &Self) -> bool {
                match (self.0, other.0) {
                    (
                        WriteCoalescingDelay::SmallNondeterministic,
                        WriteCoalescingDelay::SmallNondeterministic,
                    ) => true,
                    (
                        WriteCoalescingDelay::Milliseconds(delay_self),
                        WriteCoalescingDelay::Milliseconds(delay_other),
                    ) => delay_self == delay_other,
                    _ => false,
                }
            }
        }

        unsafe {
            let mut cluster_raw = cass_cluster_new();

            // Check the defaults
            {
                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.enable_write_coalescing);
                assert_eq!(
                    DelayEqWrapper(&cluster.session_config.write_coalescing_delay),
                    DelayEqWrapper(&WriteCoalescingDelay::SmallNondeterministic)
                );
            }

            // Provide negative delay
            {
                assert_cass_error_eq!(
                    cass_cluster_set_coalesce_delay(cluster_raw.borrow_mut(), -1),
                    CassError::CASS_ERROR_LIB_BAD_PARAMS
                );
            }

            // Provide zero delay (disables write coalescing)
            {
                assert_cass_error_eq!(
                    cass_cluster_set_coalesce_delay(cluster_raw.borrow_mut(), 0),
                    CassError::CASS_OK,
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(!cluster.session_config.enable_write_coalescing);
            }

            // Provide sub-millisecond delay
            {
                assert_cass_error_eq!(
                    cass_cluster_set_coalesce_delay(cluster_raw.borrow_mut(), 420),
                    CassError::CASS_OK,
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.enable_write_coalescing);
                assert_eq!(
                    DelayEqWrapper(&cluster.session_config.write_coalescing_delay),
                    DelayEqWrapper(&WriteCoalescingDelay::SmallNondeterministic)
                );
            }

            // Provide millisecond delay
            {
                assert_cass_error_eq!(
                    cass_cluster_set_coalesce_delay(cluster_raw.borrow_mut(), 1000),
                    CassError::CASS_OK,
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.enable_write_coalescing);
                assert_eq!(
                    DelayEqWrapper(&cluster.session_config.write_coalescing_delay),
                    DelayEqWrapper(&WriteCoalescingDelay::Milliseconds(
                        NonZero::new(1).unwrap()
                    ))
                );
            }

            // Provide delay with some microseconds remainder - this should take the floor of (micros as f64 / 1000.0)
            {
                assert_cass_error_eq!(
                    cass_cluster_set_coalesce_delay(cluster_raw.borrow_mut(), 2137),
                    CassError::CASS_OK,
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(cluster.session_config.enable_write_coalescing);
                assert_eq!(
                    DelayEqWrapper(&cluster.session_config.write_coalescing_delay),
                    DelayEqWrapper(&WriteCoalescingDelay::Milliseconds(
                        NonZero::new(2).unwrap()
                    ))
                );
            }

            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    #[ntest::timeout(100)]
    fn test_load_balancing_config() {
        unsafe {
            let mut cluster_raw = cass_cluster_new();
            {
                /* Test valid configurations */
                {
                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    assert_matches!(cluster.load_balancing_config.load_balancing_kind, None);
                    assert!(cluster.load_balancing_config.token_awareness_enabled);
                    assert!(!cluster.load_balancing_config.latency_awareness_enabled);
                }
                {
                    cass_cluster_set_token_aware_routing(cluster_raw.borrow_mut(), 0);
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_dc_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_cstr(c"eu"),
                            0, // forbid DC failover
                            0
                        ),
                        CassError::CASS_OK
                    );
                    cass_cluster_set_latency_aware_routing(cluster_raw.borrow_mut(), 1);
                    // These values cannot currently be tested to be set properly in the latency awareness builder,
                    // but at least we test that the function completed successfully.
                    cass_cluster_set_latency_aware_routing_settings(
                        cluster_raw.borrow_mut(),
                        2.,
                        1,
                        2000,
                        100,
                        40,
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    let load_balancing_kind = &cluster.load_balancing_config.load_balancing_kind;
                    match load_balancing_kind {
                        Some(LoadBalancingKind::DcAware {
                            local_dc,
                            permit_dc_failover,
                            allow_remote_dcs_for_local_cl,
                        }) => {
                            assert_eq!(local_dc, "eu");
                            assert!(!permit_dc_failover);
                            assert!(!allow_remote_dcs_for_local_cl);
                        }
                        _ => panic!("Expected preferred dc"),
                    }
                    assert!(!cluster.load_balancing_config.token_awareness_enabled);
                    assert!(cluster.load_balancing_config.latency_awareness_enabled);

                    // set preferred rack+dc
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_rack_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_cstr(c"eu-east"),
                            CassStrNulTerminated::from_cstr(c"rack1"),
                        ),
                        CassError::CASS_OK
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    let node_location_preference =
                        &cluster.load_balancing_config.load_balancing_kind;
                    match node_location_preference {
                        Some(LoadBalancingKind::RackAware {
                            local_dc,
                            local_rack,
                        }) => {
                            assert_eq!(local_dc, "eu-east");
                            assert_eq!(local_rack, "rack1");
                        }
                        _ => panic!("Expected preferred dc and rack"),
                    }

                    // set back to preferred dc
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_dc_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_cstr(c"eu"),
                            42,        // allow DC failover
                            cass_true  // allow remote DCs for local CL
                        ),
                        CassError::CASS_OK
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    let node_location_preference =
                        &cluster.load_balancing_config.load_balancing_kind;
                    match node_location_preference {
                        Some(LoadBalancingKind::DcAware {
                            local_dc,
                            permit_dc_failover,
                            allow_remote_dcs_for_local_cl,
                        }) => {
                            assert_eq!(local_dc, "eu");
                            assert!(permit_dc_failover);
                            assert!(allow_remote_dcs_for_local_cl);
                        }
                        _ => panic!("Expected preferred dc"),
                    }
                }
                /* Test invalid configurations */
                {
                    // null pointers
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_dc_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(std::ptr::null()),
                            0,
                            0
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_rack_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_cstr(c"eu"),
                            CassStrNulTerminated::from_raw(std::ptr::null()),
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_rack_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(std::ptr::null()),
                            CassStrNulTerminated::from_cstr(c"rack"),
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );

                    // empty strings
                    // Allow it, since c"" somehow clashes with #[ntest] proc macro...
                    #[allow(clippy::manual_c_str_literals)]
                    let empty_str = "\0".as_ptr() as *const i8;
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_dc_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(std::ptr::null()),
                            0,
                            0
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_rack_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_cstr(c"eu"),
                            CassStrNulTerminated::from_raw(empty_str),
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                    assert_cass_error_eq!(
                        cass_cluster_set_load_balance_rack_aware(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(empty_str),
                            CassStrNulTerminated::from_cstr(c"rack"),
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                }
            }

            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    fn test_cluster_whitelist_blacklist_filtering_config() {
        setup_tracing();

        unsafe {
            let mut cluster_raw = cass_cluster_new();

            // Check the defaults
            {
                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .whitelist_hosts
                        .is_empty()
                );
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .blacklist_hosts
                        .is_empty()
                );
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .whitelist_dc
                        .is_empty()
                );
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .blacklist_dc
                        .is_empty()
                );
            }

            // add some addresses (and some additional whitespaces)
            {
                cass_cluster_set_whitelist_filtering(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c" 127.0.0.1 ,  127.0.0.2 "),
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster.load_balancing_config.filtering.whitelist_hosts,
                    vec![
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))
                    ]
                );
            }

            // Mixed valid and unparsable addressed.
            // Unparsable addresses should be ignored.
            {
                cass_cluster_set_whitelist_filtering(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"foo, 127.0.0.3, bar,,baz"),
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster.load_balancing_config.filtering.whitelist_hosts,
                    vec![
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3))
                    ]
                );
            }

            // Provide empty string - this should clear the list.
            {
                cass_cluster_set_whitelist_filtering(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c""),
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .whitelist_hosts
                        .is_empty()
                );
            }

            // Populate the list again...
            {
                cass_cluster_set_blacklist_filtering(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_cstr(c"1.1.1.1,2.2.2.2,foo,,,,  ,3.3.3.3,"),
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster.load_balancing_config.filtering.blacklist_hosts,
                    vec![
                        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
                        IpAddr::V4(Ipv4Addr::new(2, 2, 2, 2)),
                        IpAddr::V4(Ipv4Addr::new(3, 3, 3, 3))
                    ]
                );
            }

            // ..and clear it with the null pointer
            {
                cass_cluster_set_blacklist_filtering(
                    cluster_raw.borrow_mut(),
                    CassStrNulTerminated::from_raw(std::ptr::null()),
                );

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert!(
                    cluster
                        .load_balancing_config
                        .filtering
                        .blacklist_hosts
                        .is_empty()
                );
            }

            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    #[ntest::timeout(100)]
    fn test_register_exec_profile() {
        unsafe {
            let mut cluster_raw = cass_cluster_new();
            let mut exec_profile_raw = cass_execution_profile_new();
            {
                /* Test valid configurations */
                {
                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    assert!(cluster.execution_profile_map.is_empty());
                }
                {
                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(make_c_str!("profile1")),
                            exec_profile_raw.borrow_mut()
                        ),
                        CassError::CASS_OK
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    assert!(cluster.execution_profile_map.len() == 1);
                    let _profile = cluster
                        .execution_profile_map
                        .get(&"profile1".to_owned().try_into().unwrap())
                        .unwrap();

                    let (c_str, c_strlen) = str_to_c_str_n("profile1");
                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile_n(
                            cluster_raw.borrow_mut(),
                            CassStrLenDelimited::from_raw(c_str),
                            CassStrLen::from_raw(c_strlen),
                            exec_profile_raw.borrow_mut()
                        ),
                        CassError::CASS_OK
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    assert!(cluster.execution_profile_map.len() == 1);
                    let _profile = cluster
                        .execution_profile_map
                        .get(&"profile1".to_owned().try_into().unwrap())
                        .unwrap();

                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(make_c_str!("profile2")),
                            exec_profile_raw.borrow_mut()
                        ),
                        CassError::CASS_OK
                    );

                    let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                    assert!(cluster.execution_profile_map.len() == 2);
                    let _profile = cluster
                        .execution_profile_map
                        .get(&"profile2".to_owned().try_into().unwrap())
                        .unwrap();
                }

                /* Test invalid configurations */
                {
                    // NULL name
                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(std::ptr::null()),
                            exec_profile_raw.borrow_mut()
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                }
                {
                    // empty name
                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(make_c_str!("")),
                            exec_profile_raw.borrow_mut()
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                }
                {
                    // NULL profile
                    assert_cass_error_eq!(
                        cass_cluster_set_execution_profile(
                            cluster_raw.borrow_mut(),
                            CassStrNulTerminated::from_raw(make_c_str!("profile1")),
                            BoxFFI::null_mut(),
                        ),
                        CassError::CASS_ERROR_LIB_BAD_PARAMS
                    );
                }
                // Make sure that invalid configuration did not influence the profile map

                let cluster = BoxFFI::as_ref(cluster_raw.borrow()).unwrap();
                assert_eq!(
                    cluster
                        .execution_profile_map
                        .keys()
                        .cloned()
                        .collect::<HashSet<_>>(),
                    vec![
                        ExecProfileName::try_from("profile1".to_owned()).unwrap(),
                        "profile2".to_owned().try_into().unwrap()
                    ]
                    .into_iter()
                    .collect::<HashSet<ExecProfileName>>()
                );
            }

            cass_execution_profile_free(exec_profile_raw);
            cass_cluster_free(cluster_raw);
        }
    }

    #[test]
    #[ntest::timeout(100)]
    fn test_driver_config_reporting() {
        unsafe {
            let mut cluster_raw = cass_cluster_new();

            let is_enabled = |cluster_raw: &CassOwnedExclusivePtr<CassCluster, CMut>| {
                BoxFFI::as_ref(cluster_raw.borrow())
                    .unwrap()
                    .session_config
                    .driver_config_reporting
            };

            // The report is enabled by default.
            assert!(is_enabled(&cluster_raw));

            cass_cluster_set_driver_config_reporting(cluster_raw.borrow_mut(), cass_false);
            assert!(!is_enabled(&cluster_raw));

            cass_cluster_set_driver_config_reporting(cluster_raw.borrow_mut(), cass_true);
            assert!(is_enabled(&cluster_raw));

            // A null cluster pointer is ignored.
            cass_cluster_set_driver_config_reporting(BoxFFI::null_mut(), cass_false);

            cass_cluster_free(cluster_raw);
        }
    }
}
