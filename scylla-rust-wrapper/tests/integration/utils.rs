use bytes::BytesMut;
use libc::c_char;
use scylladb::api::error::{CassError, cass_error_desc};
use scylladb::api::future::{
    CassFuture, cass_future_error_code, cass_future_error_message, cass_future_free,
    cass_future_wait,
};
use scylladb::argconv::{CMut, CassOwnedSharedPtr, CassStrLen, CassStrLenDelimited};
use scylladb::types::size_t;
use std::collections::HashMap;
use std::ffi::CString;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;

use scylla_proxy::{
    Condition, Node, Proxy, ProxyError, Reaction as _, RequestFrame, RequestOpcode,
    RequestReaction, RequestRule, ResponseFrame, RunningProxy,
};

pub(crate) fn setup_tracing() {
    let _ = tracing_subscriber::fmt::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(tracing_subscriber::fmt::TestWriter::new())
        .try_init();
}

macro_rules! make_c_str {
    ($str:literal) => {
        concat!($str, "\0").as_ptr() as *const std::ffi::c_char
    };
}
pub(crate) use make_c_str;

pub(crate) async fn test_with_3_node_dry_mode_cluster<I, F>(
    initial_request_rules: impl Fn() -> I,
    test: F,
) -> Result<(), ProxyError>
where
    I: IntoIterator<Item = RequestRule>,
    F: FnOnce([String; 3], RunningProxy) -> RunningProxy + Send + 'static,
{
    test_with_dry_mode_cluster(initial_request_rules, test).await
}

/// Runs `test` with a dry-mode proxy of `N` nodes. The closure gets the URI of
/// each node, so its first parameter sets `N`, for example `[String; 1]`.
pub(crate) async fn test_with_dry_mode_cluster<const N: usize, I, F>(
    initial_request_rules: impl Fn() -> I,
    test: F,
) -> Result<(), ProxyError>
where
    I: IntoIterator<Item = RequestRule>,
    F: FnOnce([String; N], RunningProxy) -> RunningProxy + Send + 'static,
{
    let proxy_uris: [String; N] =
        std::array::from_fn(|_| format!("{}:9042", scylla_proxy::get_exclusive_local_address()));

    let proxy = Proxy::new(proxy_uris.each_ref().map(|proxy_uri| {
        Node::builder()
            .proxy_address(SocketAddr::from_str(proxy_uri).unwrap())
            .request_rules(Vec::from_iter(initial_request_rules()))
            .build_dry_mode()
    }));

    let running_proxy = proxy.run().await.unwrap();

    let running_proxy = tokio::task::spawn_blocking(|| test(proxy_uris, running_proxy))
        .await
        .unwrap();

    running_proxy.finish().await
}

#[track_caller]
pub(crate) fn assert_cass_error_eq(errcode1: CassError, errcode2: CassError) {
    unsafe {
        assert_eq!(
            errcode1,
            errcode2,
            "expected \"{}\", instead got \"{}\"",
            cass_error_desc(errcode1).to_str().unwrap(),
            cass_error_desc(errcode2).to_str().unwrap()
        );
    }
}

#[track_caller]
pub(crate) unsafe fn cass_future_wait_check_and_free(fut: CassOwnedSharedPtr<CassFuture, CMut>) {
    unsafe { cass_future_wait(fut.borrow()) };
    let errcode = unsafe { cass_future_error_code(fut.borrow()) };
    if errcode != CassError::CASS_OK {
        let mut message: *const c_char = std::ptr::null();
        let mut message_len: size_t = 0;
        unsafe { cass_future_error_message(fut.borrow(), &mut message, &mut message_len) };
        panic!(
            "Expected CASS_OK, got an error: <{:?}>, with message: {:?}",
            unsafe { cass_error_desc(errcode).to_str() },
            unsafe {
                CassStrLenDelimited::from_raw(message).to_str(CassStrLen::from_raw(message_len))
            },
        );
    }

    unsafe { cass_future_free(fut) };
}

#[track_caller]
pub(crate) unsafe fn cass_future_result_wait_expect_server_error_and_free(
    fut: CassOwnedSharedPtr<CassFuture, CMut>,
) {
    unsafe { cass_future_wait(fut.borrow()) };
    // We expect a server error, so we check for that.
    let errcode = unsafe { cass_future_error_code(fut.borrow()) };
    if errcode != CassError::CASS_ERROR_SERVER_SERVER_ERROR {
        if errcode == CassError::CASS_OK {
            panic!("Expected CASS_ERROR_SERVER_SERVER_ERROR, got CASS_OK");
        } else {
            let mut message: *const c_char = std::ptr::null();
            let mut message_len: size_t = 0;
            unsafe { cass_future_error_message(fut.borrow(), &mut message, &mut message_len) };
            panic!(
                "Expected CASS_ERROR_SERVER_SERVER_ERROR, got a different error: <{:?}>, with message: {:?}",
                unsafe { cass_error_desc(errcode).to_str() },
                unsafe {
                    CassStrLenDelimited::from_raw(message).to_str(CassStrLen::from_raw(message_len))
                },
            );
        }
    }
    unsafe { cass_future_free(fut) };
}

pub(crate) fn handshake_rules() -> impl IntoIterator<Item = RequestRule> {
    [
        RequestRule(
            Condition::RequestOpcode(RequestOpcode::Options),
            RequestReaction::forge_response(Arc::new(move |frame: RequestFrame| {
                ResponseFrame::forged_supported(frame.params, &HashMap::new()).unwrap()
            })),
        ),
        RequestRule(
            Condition::RequestOpcode(RequestOpcode::Startup)
                .or(Condition::RequestOpcode(RequestOpcode::Register)),
            RequestReaction::forge_response(Arc::new(move |frame: RequestFrame| {
                ResponseFrame::forged_ready(frame.params)
            })),
        ),
    ]
}

// As these are very generic, they should be put last in the rules Vec.
pub(crate) fn generic_drop_queries_rules() -> impl IntoIterator<Item = RequestRule> {
    [RequestRule(
        Condition::any([
            Condition::RequestOpcode(RequestOpcode::Query),
            Condition::RequestOpcode(RequestOpcode::Execute),
            Condition::RequestOpcode(RequestOpcode::Prepare),
            Condition::RequestOpcode(RequestOpcode::Batch),
        ]),
        // We won't respond to any queries (including metadata fetch),
        // but the driver will manage to continue with dummy metadata.
        RequestReaction::forge().server_error(),
    )]
}

/// A set of rules that are needed to finish session initialization.
// They are used in tests that require a session to be connected.
// All connections are successfully negotiated.
// All requests are replied with a server error.
pub(crate) fn mock_init_rules() -> impl IntoIterator<Item = RequestRule> {
    handshake_rules()
        .into_iter()
        .chain(std::iter::once(RequestRule(
            Condition::RequestOpcode(RequestOpcode::Query)
                .or(Condition::RequestOpcode(RequestOpcode::Prepare))
                .or(Condition::RequestOpcode(RequestOpcode::Batch)),
            // We won't respond to any queries (including metadata fetch),
            // but the driver will manage to continue with dummy metadata.
            RequestReaction::forge().server_error(),
        )))
}

pub(crate) fn drop_metadata_queries_rules() -> impl IntoIterator<Item = RequestRule> {
    [RequestRule(
        Condition::ConnectionRegisteredAnyEvent.and(Condition::or(
            Condition::RequestOpcode(RequestOpcode::Query),
            Condition::or(
                Condition::RequestOpcode(RequestOpcode::Prepare),
                Condition::RequestOpcode(RequestOpcode::Execute),
            ),
        )),
        RequestReaction::forge().server_error(),
    )]
}

pub(crate) fn proxy_uris_to_contact_points<const N: usize>(proxy_uris: [String; N]) -> CString {
    let contact_points = proxy_uris
        .iter()
        .map(|s| s.as_str().split_once(':').unwrap().0)
        .collect::<Vec<_>>()
        .join(",");
    CString::new(contact_points).expect("Failed to create CString from contact points")
}

/// This assumes 0 bind variables and 0 returned columns.
pub(crate) fn forge_prepare_response(request_frame: RequestFrame) -> ResponseFrame {
    ResponseFrame::new(
        request_frame.params.for_response(),
        scylla_proxy::ResponseOpcode::Result,
        {
            let mut body = BytesMut::new();

            // Write result kind for prepared statement.
            const RESULT_KIND_PREPARED: i32 = 0x0004;
            scylla_cql::frame::types::write_int(RESULT_KIND_PREPARED, &mut body);

            // Write prepared metadata.
            {
                // Write the prepared statement ID length.
                scylla_cql::frame::types::write_short(1, &mut body);

                // Write the prepared statement ID (1 byte long).
                body.extend_from_slice(&42_i8.to_be_bytes());

                // Write flags
                let flags = 0; // No GLOBAL_TABLES_SPEC
                scylla_cql::frame::types::write_int(flags, &mut body);

                // Write col count
                scylla_cql::frame::types::write_int(0, &mut body);

                // Write pk count
                scylla_cql::frame::types::write_int(0, &mut body);

                // No pk indices.

                // No column specs.
            }

            // Write result metadata.
            {
                // Write flags
                let flags = 0; // Neither of: GLOBAL_TABLES_SPEC, HAS_MORE_PAGES, NO_METADATA.
                scylla_cql::frame::types::write_int(flags, &mut body);

                // Write col count
                scylla_cql::frame::types::write_int(0, &mut body);

                // No column specs.
            }

            body.freeze()
        },
    )
}
