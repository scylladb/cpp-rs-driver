//! End-to-end Client Routes coverage through the C API.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use scylla::cluster::KnownNode;
use scylla_ccm_bridge::CLUSTER_VERSION;
use scylla_ccm_bridge::client_routes::{
    ClientRoutesCluster, drain_feedback, run_client_routes_test,
};
use scylla_ccm_bridge::cluster::ClusterOptions;
use scylla_ccm_bridge::node::NodeId;

use scylladb::api::cluster::{
    cass_cluster_add_client_routes_proxy_with_hostname_override, cass_cluster_free,
    cass_cluster_new, cass_cluster_set_contact_points, cass_cluster_set_port,
};
use scylladb::api::error::CassError;
use scylladb::api::integration_testing::testing_session_wait_for_pools_connected;
use scylladb::api::session::{
    cass_session_close, cass_session_connect, cass_session_execute, cass_session_free,
    cass_session_new,
};
use scylladb::api::statement::{cass_statement_free, cass_statement_new};
use scylladb::argconv::CassStrNulTerminated;

use crate::utils::{assert_cass_error_eq, cass_future_wait_check_and_free, setup_tracing};

use super::warn_if_partial_cluster_version;

/// The connection ID that the harness gives to the routes of its only DC.
const CONNECTION_ID: &CStr = c"rust-driver-test-dc0";
const TIMEOUT: Duration = Duration::from_secs(10);

fn cluster_3_nodes() -> ClusterOptions {
    ClusterOptions {
        name: "cpp_rs_client_routes_3_nodes".to_owned(),
        version: CLUSTER_VERSION.clone(),
        nodes_per_dc: vec![3],
        ..ClusterOptions::default()
    }
}

fn contact_point(plc: &ClientRoutesCluster) -> SocketAddr {
    match plc.make_session_builder().config.known_nodes.as_slice() {
        [KnownNode::Hostname(address)] => address.parse().unwrap(),
        other => panic!("expected one contact point, got {other:?}"),
    }
}

/// A session with one contact point must reach every node through its route,
/// and it must read the routes again when they change.
///
/// The harness puts a proxy behind each route. The driver does not know the
/// addresses of the proxies, so a query that a proxy sees came through a route.
///
/// The C API calls block, and they use `block_on` of the driver's own runtime.
/// Tokio forbids that in async code, so the test needs `block_in_place`.
/// `spawn_blocking` does not work here, because `plc` is borrowed.
/// The runtime is multi-threaded, because `block_in_place` requires it and the
/// proxies must run while the C API blocks this thread.
#[tokio::test(flavor = "multi_thread")]
#[ntest::timeout(600000)]
async fn client_routes_c_api_end_to_end() {
    setup_tracing();
    warn_if_partial_cluster_version();

    run_client_routes_test(cluster_3_nodes, async |plc: &mut ClientRoutesCluster| {
        tokio::task::block_in_place(|| unsafe { run_test(plc) })
    })
    .await;
}

unsafe fn run_test(plc: &mut ClientRoutesCluster) {
    let contact_point = contact_point(plc);
    let contact_host = CString::new(contact_point.ip().to_string()).unwrap();

    unsafe {
        let mut cluster = cass_cluster_new();
        for result in [
            cass_cluster_set_contact_points(
                cluster.borrow_mut(),
                CassStrNulTerminated::from_cstr(&contact_host),
            ),
            cass_cluster_set_port(cluster.borrow_mut(), contact_point.port().into()),
            cass_cluster_add_client_routes_proxy_with_hostname_override(
                cluster.borrow_mut(),
                CassStrNulTerminated::from_cstr(CONNECTION_ID),
                CassStrNulTerminated::from_cstr(c"127.0.0.1"),
            ),
        ] {
            assert_cass_error_eq(CassError::CASS_OK, result);
        }

        let session = cass_session_new();
        cass_future_wait_check_and_free(cass_session_connect(
            session.borrow(),
            cluster.borrow().into_c_const(),
        ));
        // The harness posts the routes to one node, so the node that the driver
        // reads them from can still lack them. In that case, the driver
        // connects to the nodes only after it gets CLIENT_ROUTES_CHANGE.
        assert!(
            testing_session_wait_for_pools_connected(session.borrow().into_c_const(), TIMEOUT),
            "the driver did not connect to every node"
        );

        let mut feedback = plc.setup_query_feedback();
        let mut not_reached: HashSet<NodeId> = feedback.keys().copied().collect();
        assert_eq!(not_reached.len(), 3);

        // The load balancing policy picks a random node for each query, so the
        // number of queries that it takes to reach every node is not fixed.
        let deadline = Instant::now() + TIMEOUT;
        while !not_reached.is_empty() {
            assert!(
                Instant::now() < deadline,
                "no query reached nodes {not_reached:?}"
            );
            let statement = cass_statement_new(
                CassStrNulTerminated::from_cstr(c"SELECT host_id FROM system.local"),
                0,
            );
            cass_future_wait_check_and_free(cass_session_execute(
                session.borrow(),
                statement.borrow().into_c_const(),
            ));
            cass_statement_free(statement);

            let (queries_per_node, _) = drain_feedback(&mut feedback);
            not_reached.retain(|node| queries_per_node[node] == 0);
        }

        // On CLIENT_ROUTES_CHANGE, the driver must read the routes again.
        let mut requeries = plc.setup_event_requery_detection();
        let control_connections = plc.inject_event(&plc.active_node_ids());
        assert_eq!(control_connections, 1);
        let deadline = Instant::now() + TIMEOUT;
        while drain_feedback(&mut requeries).1 == 0 {
            assert!(
                Instant::now() < deadline,
                "the driver did not read the routes again after CLIENT_ROUTES_CHANGE"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        cass_future_wait_check_and_free(cass_session_close(session.borrow()));
        cass_session_free(session);
        cass_cluster_free(cluster);
    }
}
