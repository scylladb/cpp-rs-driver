use std::collections::HashMap;
use std::ffi::c_uint;
use std::sync::Arc;

use scylla_cql::frame::request::options;
use scylla_cql::frame::types;
use scylla_proxy::{
    Condition, ProxyError, Reaction as _, RequestFrame, RequestOpcode, RequestReaction,
    RequestRule, ResponseFrame, RunningProxy, WorkerError,
};
use scylladb::{
    api::{
        cluster::{
            CassCluster, cass_cluster_free, cass_cluster_new, cass_cluster_set_client_id,
            cass_cluster_set_contact_points, cass_cluster_set_driver_config_reporting,
            cass_cluster_set_load_balance_dc_aware, cass_cluster_set_retry_policy,
        },
        error::CassError,
        retry_policy::{
            cass_retry_policy_downgrading_consistency_new, cass_retry_policy_free,
            cass_retry_policy_logging_new,
        },
        session::{
            CassSession, cass_session_connect, cass_session_free, cass_session_get_client_id,
            cass_session_get_session_id, cass_session_new,
        },
        uuid::CassUuid,
    },
    argconv::{CMut, CassBorrowedExclusivePtr, CassBorrowedSharedPtr, CassStrNulTerminated},
    types::{cass_bool_t, cass_false, cass_true},
};
use tokio::sync::mpsc;
use tracing::instrument::WithSubscriber as _;

use crate::utils::{
    assert_cass_error_eq, cass_future_wait_check_and_free, make_c_str, mock_init_rules,
    proxy_uris_to_contact_points, setup_tracing, test_with_dry_mode_cluster,
};

/// Connects a session to a single-node dry-mode proxy:
/// - Before the connect, the test calls `configure_cluster` on the cluster.
/// - After the connect, the test calls `inspect_session` on the session.
///
/// Returns the options of the STARTUP frames that the driver sent until
/// `cass_session_connect()` completed, and the value of `inspect_session`.
///
/// The returned frames include the frame of the control connection:
/// - The session waits for the control connection before it completes the connect.
/// - The proxy sends the feedback before it replies to STARTUP.
async fn startup_options_of_new_session<T: Send + 'static>(
    configure_cluster: impl FnOnce(CassBorrowedExclusivePtr<'_, CassCluster, CMut>) + Send + 'static,
    inspect_session: impl FnOnce(CassBorrowedSharedPtr<'_, CassSession, CMut>) -> T + Send + 'static,
) -> (Vec<HashMap<String, String>>, T) {
    let (startup_tx, mut startup_rx) = mpsc::unbounded_channel();

    // The proxy applies only the first rule that matches. So this rule must
    // reply to STARTUP itself, and it must come before `mock_init_rules()`.
    let rules = || {
        std::iter::once(RequestRule(
            Condition::RequestOpcode(RequestOpcode::Startup),
            RequestReaction::forge_response(Arc::new(|frame: RequestFrame| {
                ResponseFrame::forged_ready(frame.params)
            }))
            .with_feedback_when_performed(startup_tx.clone()),
        ))
        .chain(mock_init_rules())
    };

    let (result_tx, result_rx) = std::sync::mpsc::channel();

    let res = test_with_dry_mode_cluster(
        rules,
        move |proxy_uris: [String; 1], proxy: RunningProxy| {
            unsafe {
                let mut cluster_raw = cass_cluster_new();
                let contact_points = proxy_uris_to_contact_points(proxy_uris);
                assert_cass_error_eq(
                    cass_cluster_set_contact_points(
                        cluster_raw.borrow_mut(),
                        CassStrNulTerminated::from_raw(contact_points.as_ptr()),
                    ),
                    CassError::CASS_OK,
                );
                configure_cluster(cluster_raw.borrow_mut());

                let session_raw = cass_session_new();
                cass_future_wait_check_and_free(cass_session_connect(
                    session_raw.borrow(),
                    cluster_raw.borrow().into_c_const(),
                ));
                let inspected = inspect_session(session_raw.borrow());

                let mut startup_options = Vec::new();
                while let Ok((frame, _shard)) = startup_rx.try_recv() {
                    startup_options.push(types::read_string_map(&mut &*frame.body).unwrap());
                }
                result_tx.send((startup_options, inspected)).unwrap();

                cass_session_free(session_raw);
                cass_cluster_free(cluster_raw);
            }

            proxy
        },
    )
    .with_current_subscriber()
    .await;

    match res {
        Ok(()) => (),
        Err(ProxyError::Worker(WorkerError::DriverDisconnected(_))) => (),
        Err(err) => panic!("{}", err),
    }

    let (startup_options, inspected) = result_rx.recv().unwrap();

    // Without any frame, a check that applies to all frames passes trivially.
    assert!(
        !startup_options.is_empty(),
        "the proxy got no STARTUP frame"
    );

    (startup_options, inspected)
}

/// The client ID belongs to the application. So if the application does not set
/// a client ID, the driver does not send `CLIENT_ID`.
#[tokio::test]
#[ntest::timeout(30000)]
async fn unset_client_id_is_not_sent() {
    setup_tracing();

    let (startup_options, client_id) = startup_options_of_new_session(
        |_cluster| {},
        |session| unsafe { cass_session_get_client_id(session) },
    )
    .await;

    for opts in &startup_options {
        assert_eq!(opts.get(options::CLIENT_ID), None);
    }
    // A zero UUID means that the server got no client ID.
    assert_eq!(uuid::Uuid::from(client_id), uuid::Uuid::nil());
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn client_id_of_cluster_is_sent() {
    setup_tracing();

    let cluster_client_id = CassUuid {
        time_and_version: 2137,
        clock_seq_and_node: 7312,
    };

    let (startup_options, session_client_id) = startup_options_of_new_session(
        move |cluster| unsafe { cass_cluster_set_client_id(cluster, cluster_client_id) },
        |session| unsafe { cass_session_get_client_id(session) },
    )
    .await;

    assert_eq!(session_client_id, cluster_client_id);
    let expected = uuid::Uuid::from(cluster_client_id).to_string();
    for opts in &startup_options {
        assert_eq!(opts.get(options::CLIENT_ID), Some(&expected));
    }
}

/// `cass_session_get_session_id()` returns the `SESSION_ID` that the session
/// sent. Rust Driver tests that each connection of the session sends it.
#[tokio::test]
#[ntest::timeout(30000)]
async fn session_id_of_session_is_sent() {
    setup_tracing();

    let (startup_options, (errcode, session_id)) = startup_options_of_new_session(
        |_cluster| {},
        |session| unsafe {
            let mut session_id = CassUuid {
                time_and_version: 0,
                clock_seq_and_node: 0,
            };
            let errcode = cass_session_get_session_id(session.into_c_const(), &mut session_id);
            (errcode, session_id)
        },
    )
    .await;

    assert_cass_error_eq(errcode, CassError::CASS_OK);
    let expected = uuid::Uuid::from(session_id).to_string();
    assert!(
        startup_options
            .iter()
            .any(|opts| opts.get(options::SESSION_ID) == Some(&expected)),
        "no STARTUP frame has the SESSION_ID of the session"
    );
}

// Rust Driver tests the content of the driver configuration report and the
// connections that send it. So the tests below check only these parts:
// - if a report is present,
// - if the report describes the policies that we wrap,
// - if the report describes our host filter.

#[tokio::test]
#[ntest::timeout(30000)]
async fn driver_config_is_reported_only_when_enabled() {
    setup_tracing();

    struct TestCase {
        name: &'static str,
        /// The value for `cass_cluster_set_driver_config_reporting()`.
        /// `None` means that the test does not call the function.
        enabled: Option<cass_bool_t>,
        expect_report: bool,
    }

    let test_cases = [
        TestCase {
            name: "default",
            enabled: None,
            expect_report: true,
        },
        TestCase {
            name: "enabled",
            enabled: Some(cass_true),
            expect_report: true,
        },
        TestCase {
            name: "disabled",
            enabled: Some(cass_false),
            expect_report: false,
        },
    ];

    for test in test_cases {
        let enabled = test.enabled;
        let (startup_options, ()) = startup_options_of_new_session(
            move |cluster| {
                if let Some(enabled) = enabled {
                    unsafe { cass_cluster_set_driver_config_reporting(cluster, enabled) }
                }
            },
            |_session| {},
        )
        .await;

        let reported = startup_options
            .iter()
            .any(|opts| opts.contains_key(options::DRIVER_CONFIG));
        assert_eq!(
            reported, test.expect_report,
            "subcase {}: a STARTUP frame has DRIVER_CONFIG: {reported}",
            test.name
        );
    }
}

/// Returns the driver configuration report from the STARTUP frames, as JSON.
fn driver_config_report(startup_options: &[HashMap<String, String>]) -> serde_json::Value {
    let report = startup_options
        .iter()
        .find_map(|opts| opts.get(options::DRIVER_CONFIG))
        .expect("no STARTUP frame has a DRIVER_CONFIG option");
    serde_json::from_str(report).unwrap()
}

/// We wrap each load balancing policy in `FilteringLoadBalancingPolicy`. The
/// report must describe the policy inside, not only give the name of the wrapper.
#[tokio::test]
#[ntest::timeout(30000)]
async fn driver_config_describes_the_wrapped_load_balancing_policy() {
    setup_tracing();

    let (startup_options, ()) = startup_options_of_new_session(
        |cluster| unsafe {
            assert_cass_error_eq(
                cass_cluster_set_load_balance_dc_aware(
                    cluster,
                    CassStrNulTerminated::from_raw(make_c_str!("dc1")),
                    0,
                    cass_false,
                ),
                CassError::CASS_OK,
            );
        },
        |_session| {},
    )
    .await;

    let report = driver_config_report(&startup_options);
    let load_balancing = &report["query"]["load-balancing"];

    assert_eq!(load_balancing["policy"]["type"], "token-aware");
    assert_eq!(load_balancing["node-preference"]["type"], "dc");
    assert_eq!(load_balancing["node-preference"]["local-dc"], "dc1");
}

/// The report must describe the policy inside a logging retry policy, not only
/// give the name of the logging policy.
#[tokio::test]
#[ntest::timeout(30000)]
async fn driver_config_describes_the_wrapped_retry_policy() {
    setup_tracing();

    let (startup_options, ()) = startup_options_of_new_session(
        |cluster| unsafe {
            // Not the default policy, so the test can tell the child policy
            // from the default.
            let child_policy = cass_retry_policy_downgrading_consistency_new();
            let logging_policy = cass_retry_policy_logging_new(child_policy.borrow());
            cass_cluster_set_retry_policy(cluster, logging_policy.borrow());
            cass_retry_policy_free(logging_policy);
            cass_retry_policy_free(child_policy);
        },
        |_session| {},
    )
    .await;

    let report = driver_config_report(&startup_options);

    assert_eq!(
        report["query"]["retry"]["policy"]["type"],
        "downgrading-consistency"
    );
}

/// If a DC-aware policy uses no remote hosts, our host filter accepts only the
/// nodes of the local datacenter. So the report must show this datacenter as the
/// part of the cluster that the driver connects to.
#[tokio::test]
#[ntest::timeout(30000)]
async fn driver_config_describes_the_datacenter_of_the_host_filter() {
    setup_tracing();

    struct TestCase {
        name: &'static str,
        /// The `used_hosts_per_remote_dc` argument of
        /// `cass_cluster_set_load_balance_dc_aware()`.
        used_hosts_per_remote_dc: c_uint,
        /// `Null` means that the report has no `connection.node-preference`.
        expected_node_preference: serde_json::Value,
    }

    let test_cases = [
        TestCase {
            name: "no remote hosts",
            used_hosts_per_remote_dc: 0,
            expected_node_preference: serde_json::json!({"type": "dc", "local-dc": "dc1"}),
        },
        TestCase {
            name: "remote hosts",
            used_hosts_per_remote_dc: 1,
            expected_node_preference: serde_json::Value::Null,
        },
    ];

    for test in test_cases {
        let used_hosts_per_remote_dc = test.used_hosts_per_remote_dc;
        let (startup_options, ()) = startup_options_of_new_session(
            move |cluster| unsafe {
                assert_cass_error_eq(
                    cass_cluster_set_load_balance_dc_aware(
                        cluster,
                        CassStrNulTerminated::from_raw(make_c_str!("dc1")),
                        used_hosts_per_remote_dc,
                        cass_false,
                    ),
                    CassError::CASS_OK,
                );
            },
            |_session| {},
        )
        .await;

        let report = driver_config_report(&startup_options);

        assert_eq!(
            report["connection"]["node-preference"], test.expected_node_preference,
            "subcase: {}",
            test.name
        );
    }
}
