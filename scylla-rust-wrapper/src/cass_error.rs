use crate::argconv::*;
use crate::cql_types::{CassConsistency, CassWriteType};
use crate::types::*;
use scylla::deserialize::DeserializationError;
use scylla::errors::{
    BadKeyspaceName, BadQuery, ConnectionPoolError, DbError, ExecutionError, MetadataError,
    MetadataFetchErrorKind, NewSessionError, NextRowError, PrepareError, RequestAttemptError,
    RequestError, SerializationError, WriteType,
};
use scylla::frame::frame_errors::ResultMetadataAndRowsCountParseError;
use scylla::statement::Consistency;
use thiserror::Error;

// Re-export error types.
pub use crate::cass_error_types::{CassError, CassErrorSource};
use crate::statements::statement::UnknownNamedParameterError;

pub(crate) trait ToCassError {
    fn to_cass_error(&self) -> CassError;
}

/// Gives the server error that a driver error holds, if any.
///
/// Each implementation follows the same path as `to_cass_error()` of its
/// type: if `to_cass_error()` gives the code of a server error, `db_error()`
/// gives this server error. `cass_error_result_code()` and the
/// `cass_error_result_*` accessors both use it, so the code and the details
/// of an error result come from the same server error.
trait DbErrorSource {
    fn db_error(&self) -> Option<&DbError>;
}

impl ToCassError for CassErrorResult {
    fn to_cass_error(&self) -> CassError {
        // The accessors read the details of this server error.
        if let Some(db_error) = self.db_error() {
            return db_error.to_cass_error();
        }

        match self {
            CassErrorResult::Execution(execution_error) => execution_error.to_cass_error(),

            // TODO:
            // For now let's leave these as LIB_INVALID_DATA.
            // I don't see any variants that would make more sense.
            // TBH, I'm almost sure that we should introduce additional enum variants
            // of CassError in the future ~ muzarski.
            CassErrorResult::ResultMetadataLazyDeserialization(_) => {
                CassError::CASS_ERROR_LIB_INVALID_DATA
            }
            CassErrorResult::Deserialization(_) => CassError::CASS_ERROR_LIB_INVALID_DATA,
        }
    }
}

impl DbErrorSource for CassErrorResult {
    fn db_error(&self) -> Option<&DbError> {
        match self {
            CassErrorResult::Execution(execution_error) => execution_error.db_error(),
            CassErrorResult::ResultMetadataLazyDeserialization(_)
            | CassErrorResult::Deserialization(_) => None,
        }
    }
}

impl ToCassError for ExecutionError {
    fn to_cass_error(&self) -> CassError {
        match self {
            ExecutionError::BadQuery(bad_query) => bad_query.to_cass_error(),
            ExecutionError::RequestTimeout(_) => CassError::CASS_ERROR_LIB_REQUEST_TIMED_OUT,
            ExecutionError::EmptyPlan => CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE,
            // The driver gives this error when the metadata refresh after a
            // schema change fails. The server already ran the statement, so the
            // code is a client-side code, as for `SchemaAgreementError`.
            ExecutionError::MetadataError(_) => CassError::CASS_ERROR_LIB_INVALID_STATE,
            ExecutionError::ConnectionPoolError(e) => e.to_cass_error(),
            ExecutionError::PrepareError(e) => e.to_cass_error(),
            ExecutionError::LastAttemptError(e) => e.to_cass_error(),
            ExecutionError::UseKeyspaceError(_) => CassError::CASS_ERROR_LIB_UNABLE_TO_SET_KEYSPACE,
            ExecutionError::SchemaAgreementError(_) => CassError::CASS_ERROR_LIB_INVALID_STATE,
            // ExecutionError is non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl DbErrorSource for ExecutionError {
    fn db_error(&self) -> Option<&DbError> {
        match self {
            ExecutionError::PrepareError(e) => e.db_error(),
            ExecutionError::LastAttemptError(e) => e.db_error(),
            // `to_cass_error()` gives a client-side code for these errors,
            // also when they hold a server error.
            ExecutionError::BadQuery(_)
            | ExecutionError::RequestTimeout(_)
            | ExecutionError::EmptyPlan
            | ExecutionError::MetadataError(_)
            | ExecutionError::ConnectionPoolError(_)
            | ExecutionError::UseKeyspaceError(_)
            | ExecutionError::SchemaAgreementError(_) => None,
            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => None,
        }
    }
}

impl ToCassError for ConnectionPoolError {
    fn to_cass_error(&self) -> CassError {
        CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE
    }
}

impl ToCassError for PrepareError {
    fn to_cass_error(&self) -> CassError {
        match self {
            PrepareError::ConnectionPoolError(e) => e.to_cass_error(),
            PrepareError::AllAttemptsFailed { first_attempt } => first_attempt.to_cass_error(),
            PrepareError::PreparedStatementIdsMismatch => {
                CassError::CASS_ERROR_SERVER_PROTOCOL_ERROR
            }

            // PrepareError is non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl DbErrorSource for PrepareError {
    fn db_error(&self) -> Option<&DbError> {
        match self {
            PrepareError::AllAttemptsFailed { first_attempt } => first_attempt.db_error(),
            PrepareError::ConnectionPoolError(_) | PrepareError::PreparedStatementIdsMismatch => {
                None
            }
            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => None,
        }
    }
}

impl ToCassError for RequestAttemptError {
    fn to_cass_error(&self) -> CassError {
        match self {
            RequestAttemptError::SerializationError(e) => e.to_cass_error(),
            RequestAttemptError::CqlRequestSerialization(_) => {
                CassError::CASS_ERROR_LIB_MESSAGE_ENCODE
            }
            RequestAttemptError::UnableToAllocStreamId => CassError::CASS_ERROR_LIB_NO_STREAMS,
            RequestAttemptError::BrokenConnectionError(_) => {
                CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE
            }
            RequestAttemptError::BodyExtensionsParseError(_) => {
                CassError::CASS_ERROR_LIB_INVALID_DATA
            }
            RequestAttemptError::CqlResultParseError(_) => CassError::CASS_ERROR_LIB_INVALID_DATA,
            RequestAttemptError::CqlErrorParseError(_) => CassError::CASS_ERROR_LIB_INVALID_DATA,
            RequestAttemptError::DbError(db_error, _) => db_error.to_cass_error(),
            RequestAttemptError::UnexpectedResponse(_) => {
                CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
            }
            RequestAttemptError::RepreparedIdChanged { .. } => {
                CassError::CASS_ERROR_LIB_INVALID_STATE
            }
            RequestAttemptError::RepreparedIdMissingInBatch => {
                CassError::CASS_ERROR_LIB_INVALID_STATE
            }
            RequestAttemptError::NonfinishedPagingState => CassError::CASS_ERROR_LIB_INVALID_STATE,

            // RequestAttemptError is non_exhaustive.
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl DbErrorSource for RequestAttemptError {
    fn db_error(&self) -> Option<&DbError> {
        match self {
            RequestAttemptError::DbError(db_error, _) => Some(db_error),
            // These errors hold no decoded server error, also when the server
            // sent an ERROR response (for example, `CqlErrorParseError`).
            RequestAttemptError::SerializationError(_)
            | RequestAttemptError::CqlRequestSerialization(_)
            | RequestAttemptError::UnableToAllocStreamId
            | RequestAttemptError::BrokenConnectionError(_)
            | RequestAttemptError::BodyExtensionsParseError(_)
            | RequestAttemptError::CqlResultParseError(_)
            | RequestAttemptError::CqlErrorParseError(_)
            | RequestAttemptError::UnexpectedResponse(_)
            | RequestAttemptError::RepreparedIdChanged { .. }
            | RequestAttemptError::RepreparedIdMissingInBatch
            | RequestAttemptError::NonfinishedPagingState => None,
            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => None,
        }
    }
}

impl ToCassError for DbError {
    fn to_cass_error(&self) -> CassError {
        match self {
            DbError::ServerError => CassError::CASS_ERROR_SERVER_SERVER_ERROR,
            DbError::ProtocolError => CassError::CASS_ERROR_SERVER_PROTOCOL_ERROR,
            DbError::AuthenticationError => CassError::CASS_ERROR_SERVER_BAD_CREDENTIALS,
            DbError::Unavailable { .. } => CassError::CASS_ERROR_SERVER_UNAVAILABLE,
            DbError::Overloaded => CassError::CASS_ERROR_SERVER_OVERLOADED,
            DbError::IsBootstrapping => CassError::CASS_ERROR_SERVER_IS_BOOTSTRAPPING,
            DbError::TruncateError => CassError::CASS_ERROR_SERVER_TRUNCATE_ERROR,
            DbError::WriteTimeout { .. } => CassError::CASS_ERROR_SERVER_WRITE_TIMEOUT,
            DbError::ReadTimeout { .. } => CassError::CASS_ERROR_SERVER_READ_TIMEOUT,
            DbError::ReadFailure { .. } => CassError::CASS_ERROR_SERVER_READ_FAILURE,
            DbError::FunctionFailure { .. } => CassError::CASS_ERROR_SERVER_FUNCTION_FAILURE,
            DbError::WriteFailure { .. } => CassError::CASS_ERROR_SERVER_WRITE_FAILURE,
            DbError::SyntaxError => CassError::CASS_ERROR_SERVER_SYNTAX_ERROR,
            DbError::Unauthorized => CassError::CASS_ERROR_SERVER_UNAUTHORIZED,
            DbError::Invalid => CassError::CASS_ERROR_SERVER_INVALID_QUERY,
            DbError::ConfigError => CassError::CASS_ERROR_SERVER_CONFIG_ERROR,
            DbError::AlreadyExists { .. } => CassError::CASS_ERROR_SERVER_ALREADY_EXISTS,
            DbError::Unprepared { .. } => CassError::CASS_ERROR_SERVER_UNPREPARED,
            DbError::Other(num) => {
                // Bindgen generates C enum wrappers with platform-dependent
                // underlying types: c_uint (u32) on Linux, c_int (i32) on
                // Windows/MSVC.  Cast to u32 to normalize.
                #[allow(clippy::unnecessary_cast)]
                let source = CassErrorSource::CASS_ERROR_SOURCE_SERVER.0 as u32;
                let code = (source << 24) | (*num as u32);
                const {
                    // On some systems enums will be signed, and on some unsigned,
                    // and we need to deal with that.
                    // What we do assume, is that on all supported systems those enums will
                    // have a size of 4 bytes. If this is not true, we wan't to fail early (at
                    // compile time).
                    assert!(std::mem::size_of::<CassError>() == 4);
                    assert!(std::mem::size_of::<CassErrorSource>() == 4);
                }
                CassError(code as _)
            }
            // TODO: add appropriate error if rate limit reached
            DbError::RateLimitReached { .. } => CassError::CASS_ERROR_SERVER_UNAVAILABLE,
            // DbError is non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for BadQuery {
    fn to_cass_error(&self) -> CassError {
        match self {
            BadQuery::ValuesTooLongForKey(_usize, _usize2) => {
                CassError::CASS_ERROR_LIB_MESSAGE_ENCODE
            }
            BadQuery::PartitionKeyExtraction => CassError::CASS_ERROR_LIB_MESSAGE_ENCODE,
            BadQuery::SerializationError(e) => e.to_cass_error(),
            BadQuery::TooManyQueriesInBatchStatement(_) => CassError::CASS_ERROR_LIB_MESSAGE_ENCODE,
            // BadQuery is non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for NewSessionError {
    fn to_cass_error(&self) -> CassError {
        match self {
            NewSessionError::FailedToResolveAnyHostname(_hostnames) => {
                CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE
            }
            NewSessionError::EmptyKnownNodesList => CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE,
            NewSessionError::MetadataError(e) => e.to_cass_error(),
            NewSessionError::UseKeyspaceError(_) => {
                CassError::CASS_ERROR_LIB_UNABLE_TO_SET_KEYSPACE
            }
            // The session options do not go together, so the parameters are bad.
            NewSessionError::IllegalConfig(_) => CassError::CASS_ERROR_LIB_BAD_PARAMS,
            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for MetadataError {
    fn to_cass_error(&self) -> CassError {
        match self {
            MetadataError::ConnectionPoolError(e) => e.to_cass_error(),
            MetadataError::FetchError(e) => match &e.error {
                // Server bug - invalid CQL type in system table.
                MetadataFetchErrorKind::InvalidColumnType(_) => {
                    CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
                }
                MetadataFetchErrorKind::PrepareError(e) => e.to_cass_error(),
                MetadataFetchErrorKind::SerializationError(e) => e.to_cass_error(),
                MetadataFetchErrorKind::NextRowError(e) => e.to_cass_error(),

                // non_exhaustive
                _ => CassError::CASS_ERROR_LAST_ENTRY,
            },
            // Remaining errors indicate a serious server bug - e.g. all peers have empty token lists.
            MetadataError::Keyspaces(_)
            | MetadataError::Peers(_)
            | MetadataError::Tables(_)
            | MetadataError::Udts(_)
            | MetadataError::ClientRoutes(_) => CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE,

            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for NextRowError {
    fn to_cass_error(&self) -> CassError {
        match self {
            // CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
            NextRowError::NextPageError(next_page_error) => match next_page_error {
                scylla::errors::NextPageError::PartitionKeyError(_) => {
                    CassError::CASS_ERROR_LIB_MESSAGE_ENCODE
                }
                scylla::errors::NextPageError::RequestFailure(e) => {
                    match e {
                        RequestError::EmptyPlan => CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE,
                        RequestError::ConnectionPoolError(e) => e.to_cass_error(),
                        RequestError::RequestTimeout(_) => {
                            CassError::CASS_ERROR_LIB_REQUEST_TIMED_OUT
                        }
                        RequestError::LastAttemptError(e) => e.to_cass_error(),
                        // non_exhaustive
                        _ => CassError::CASS_ERROR_LAST_ENTRY,
                    }
                }
                scylla::errors::NextPageError::ResultMetadataParseError(_) => {
                    CassError::CASS_ERROR_LIB_INVALID_DATA
                }
                // The wrapper gets a `NextRowError` only from a metadata fetch.
                // There, the same type check on the first page gives
                // `MetadataFetchErrorKind::InvalidColumnType`.
                scylla::errors::NextPageError::TypeCheckError(_) => {
                    CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
                }
                // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
                _ => CassError::CASS_ERROR_LAST_ENTRY,
            },
            NextRowError::RowDeserializationError(_) => CassError::CASS_ERROR_LIB_INVALID_DATA,
            // non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for BadKeyspaceName {
    fn to_cass_error(&self) -> CassError {
        match self {
            BadKeyspaceName::Empty
            | BadKeyspaceName::TooLong(_, _)
            | BadKeyspaceName::IllegalCharacter(_, _) => {
                CassError::CASS_ERROR_LIB_UNABLE_TO_SET_KEYSPACE
            }
            // non_exhaustive
            _ => CassError::CASS_ERROR_LAST_ENTRY,
        }
    }
}

impl ToCassError for SerializationError {
    fn to_cass_error(&self) -> CassError {
        if self.downcast_ref::<UnknownNamedParameterError>().is_some() {
            // It means that our custom `UnknownNamedParameterError` was returned.
            CassError::CASS_ERROR_LIB_NAME_DOES_NOT_EXIST
        } else {
            CassError::CASS_ERROR_LIB_INVALID_DATA
        }
    }
}

pub(crate) trait CassErrorMessage {
    fn msg(&self) -> String;
}

impl CassErrorMessage for CassErrorResult {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for ExecutionError {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for PrepareError {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for DbError {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for BadQuery {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for NewSessionError {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for BadKeyspaceName {
    fn msg(&self) -> String {
        self.to_string()
    }
}

impl CassErrorMessage for str {
    fn msg(&self) -> String {
        self.to_string()
    }
}

#[derive(Error, Debug)]
pub enum CassErrorResult {
    #[error(transparent)]
    Execution(#[from] ExecutionError),
    #[error(transparent)]
    ResultMetadataLazyDeserialization(#[from] ResultMetadataAndRowsCountParseError),
    #[error("Failed to deserialize first row: {0}")]
    Deserialization(#[from] DeserializationError),
}

impl FFI for CassErrorResult {
    type Origin = FromArc;
}

impl From<Consistency> for CassConsistency {
    fn from(c: Consistency) -> CassConsistency {
        match c {
            Consistency::Any => CassConsistency::CASS_CONSISTENCY_ANY,
            Consistency::One => CassConsistency::CASS_CONSISTENCY_ONE,
            Consistency::Two => CassConsistency::CASS_CONSISTENCY_TWO,
            Consistency::Three => CassConsistency::CASS_CONSISTENCY_THREE,
            Consistency::Quorum => CassConsistency::CASS_CONSISTENCY_QUORUM,
            Consistency::All => CassConsistency::CASS_CONSISTENCY_ALL,
            Consistency::LocalQuorum => CassConsistency::CASS_CONSISTENCY_LOCAL_QUORUM,
            Consistency::EachQuorum => CassConsistency::CASS_CONSISTENCY_EACH_QUORUM,
            Consistency::LocalOne => CassConsistency::CASS_CONSISTENCY_LOCAL_ONE,
            Consistency::Serial => CassConsistency::CASS_CONSISTENCY_SERIAL,
            Consistency::LocalSerial => CassConsistency::CASS_CONSISTENCY_LOCAL_SERIAL,
        }
    }
}

impl From<&WriteType> for CassWriteType {
    fn from(c: &WriteType) -> CassWriteType {
        match c {
            WriteType::Simple => CassWriteType::CASS_WRITE_TYPE_SIMPLE,
            WriteType::Batch => CassWriteType::CASS_WRITE_TYPE_BATCH,
            WriteType::UnloggedBatch => CassWriteType::CASS_WRITE_TYPE_UNLOGGED_BATCH,
            WriteType::Counter => CassWriteType::CASS_WRITE_TYPE_COUNTER,
            WriteType::BatchLog => CassWriteType::CASS_WRITE_TYPE_BATCH_LOG,
            WriteType::Cas => CassWriteType::CASS_WRITE_TYPE_CAS,
            WriteType::View => CassWriteType::CASS_WRITE_TYPE_VIEW,
            WriteType::Cdc => CassWriteType::CASS_WRITE_TYPE_CDC,
            WriteType::Other(_) => CassWriteType::CASS_WRITE_TYPE_UNKNOWN,
        }
    }
}

/// The details of a server error that the `cass_error_result_*` accessors
/// read. A field is `None` if the server error does not carry it.
///
/// `DbErrorDetails::of()` is the only match on `DbError` for all the
/// accessors. So a new `DbError` variant fails the nightly lint here once,
/// not in each accessor, and its arm decides all fields at once.
#[derive(Default)]
struct DbErrorDetails<'a> {
    consistency: Option<Consistency>,
    responses_received: Option<i32>,
    responses_required: Option<i32>,
    num_failures: Option<i32>,
    data_present: Option<bool>,
    write_type: Option<&'a WriteType>,
    keyspace: Option<&'a str>,
    table: Option<&'a str>,
    function: Option<&'a str>,
    arg_types: Option<&'a [String]>,
}

impl<'a> DbErrorDetails<'a> {
    /// The details of the server error that gives the code of the error result.
    fn of_result(error_result: &'a CassErrorResult) -> Self {
        error_result.db_error().map(Self::of).unwrap_or_default()
    }

    fn of(db_error: &'a DbError) -> Self {
        // The patterns name all fields of a variant, so a field that no
        // accessor reads must be ignored explicitly.
        match db_error {
            DbError::Unavailable {
                consistency,
                required,
                alive,
            } => Self {
                consistency: Some(*consistency),
                responses_received: Some(*alive),
                responses_required: Some(*required),
                ..Self::default()
            },
            DbError::ReadTimeout {
                consistency,
                received,
                required,
                data_present,
            } => Self {
                consistency: Some(*consistency),
                responses_received: Some(*received),
                responses_required: Some(*required),
                data_present: Some(*data_present),
                ..Self::default()
            },
            DbError::WriteTimeout {
                consistency,
                received,
                required,
                write_type,
            } => Self {
                consistency: Some(*consistency),
                responses_received: Some(*received),
                responses_required: Some(*required),
                write_type: Some(write_type),
                ..Self::default()
            },
            DbError::ReadFailure {
                consistency,
                received,
                required,
                numfailures,
                data_present,
            } => Self {
                consistency: Some(*consistency),
                responses_received: Some(*received),
                responses_required: Some(*required),
                num_failures: Some(*numfailures),
                data_present: Some(*data_present),
                ..Self::default()
            },
            DbError::WriteFailure {
                consistency,
                received,
                required,
                numfailures,
                write_type,
            } => Self {
                consistency: Some(*consistency),
                responses_received: Some(*received),
                responses_required: Some(*required),
                num_failures: Some(*numfailures),
                write_type: Some(write_type),
                ..Self::default()
            },
            DbError::AlreadyExists { keyspace, table } => Self {
                keyspace: Some(keyspace),
                table: Some(table),
                ..Self::default()
            },
            DbError::FunctionFailure {
                keyspace,
                function,
                arg_types,
            } => Self {
                keyspace: Some(keyspace),
                function: Some(function),
                arg_types: Some(arg_types),
                ..Self::default()
            },
            // The C API has no accessor for the fields of these errors.
            DbError::Unprepared { statement_id: _ }
            | DbError::RateLimitReached {
                op_type: _,
                rejected_by_coordinator: _,
            }
            | DbError::Other(_)
            | DbError::SyntaxError
            | DbError::Invalid
            | DbError::AuthenticationError
            | DbError::Unauthorized
            | DbError::ConfigError
            | DbError::Overloaded
            | DbError::IsBootstrapping
            | DbError::TruncateError
            | DbError::ServerError
            | DbError::ProtocolError => Self::default(),
            // A variant from a newer driver. `make check-nightly-lints` fails until it is named.
            _ => Self::default(),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_free(
    error_result: CassOwnedSharedPtr<CassErrorResult, CConst>,
) {
    ArcFFI::free(error_result);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_code(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> CassError {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_code!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    error_result.to_cass_error()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_consistency(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> CassConsistency {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_consistency!");
        return CassConsistency::CASS_CONSISTENCY_UNKNOWN;
    };

    DbErrorDetails::of_result(error_result).consistency.map_or(
        CassConsistency::CASS_CONSISTENCY_UNKNOWN,
        CassConsistency::from,
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_responses_received(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> cass_int32_t {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!(
            "Provided null error result pointer to cass_error_result_responses_received!"
        );
        return -1;
    };

    DbErrorDetails::of_result(error_result)
        .responses_received
        .unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_responses_required(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> cass_int32_t {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!(
            "Provided null error result pointer to cass_error_result_responses_required!"
        );
        return -1;
    };

    DbErrorDetails::of_result(error_result)
        .responses_required
        .unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_num_failures(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> cass_int32_t {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_num_failures!");
        return -1;
    };

    DbErrorDetails::of_result(error_result)
        .num_failures
        .unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_data_present(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> cass_bool_t {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_data_present!");
        return cass_false;
    };

    match DbErrorDetails::of_result(error_result).data_present {
        Some(true) => cass_true,
        Some(false) | None => cass_false,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_write_type(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> CassWriteType {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_write_type!");
        return CassWriteType::CASS_WRITE_TYPE_UNKNOWN;
    };

    DbErrorDetails::of_result(error_result)
        .write_type
        .map_or(CassWriteType::CASS_WRITE_TYPE_UNKNOWN, CassWriteType::from)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_keyspace(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
    c_keyspace: *mut *const ::std::os::raw::c_char,
    c_keyspace_len: *mut size_t,
) -> CassError {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_keyspace!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match DbErrorDetails::of_result(error_result).keyspace {
        Some(keyspace) => {
            unsafe { write_str_to_c(keyspace, c_keyspace, c_keyspace_len) };
            CassError::CASS_OK
        }
        None => CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_table(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
    c_table: *mut *const ::std::os::raw::c_char,
    c_table_len: *mut size_t,
) -> CassError {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_table!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match DbErrorDetails::of_result(error_result).table {
        Some(table) => {
            unsafe { write_str_to_c(table, c_table, c_table_len) };
            CassError::CASS_OK
        }
        None => CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_function(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
    c_function: *mut *const ::std::os::raw::c_char,
    c_function_len: *mut size_t,
) -> CassError {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_function!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match DbErrorDetails::of_result(error_result).function {
        Some(function) => {
            unsafe { write_str_to_c(function, c_function, c_function_len) };
            CassError::CASS_OK
        }
        None => CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_num_arg_types(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
) -> size_t {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_num_arg_types!");
        return 0;
    };

    DbErrorDetails::of_result(error_result)
        .arg_types
        .map_or(0, |arg_types| arg_types.len() as size_t)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_result_arg_type(
    error_result: CassBorrowedSharedPtr<CassErrorResult, CConst>,
    index: size_t,
    arg_type: *mut *const ::std::os::raw::c_char,
    arg_type_length: *mut size_t,
) -> CassError {
    let Some(error_result) = ArcFFI::as_ref(error_result) else {
        tracing::error!("Provided null error result pointer to cass_error_result_arg_type!");
        return CassError::CASS_ERROR_LIB_BAD_PARAMS;
    };

    match DbErrorDetails::of_result(error_result).arg_types {
        Some(arg_types) => {
            if index >= arg_types.len() as size_t {
                return CassError::CASS_ERROR_LIB_INDEX_OUT_OF_BOUNDS;
            }
            unsafe {
                write_str_to_c(
                    arg_types[index as usize].as_str(),
                    arg_type,
                    arg_type_length,
                )
            };
            CassError::CASS_OK
        }
        None => CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cass_error_desc(error: CassError) -> CassStrNulTerminated<'static> {
    let desc = match error {
        CassError::CASS_ERROR_LIB_BAD_PARAMS => c"Bad parameters",
        CassError::CASS_ERROR_LIB_NO_STREAMS => c"No streams available",
        CassError::CASS_ERROR_LIB_UNABLE_TO_INIT => c"Unable to initialize",
        CassError::CASS_ERROR_LIB_MESSAGE_ENCODE => c"Unable to encode message",
        CassError::CASS_ERROR_LIB_HOST_RESOLUTION => c"Unable to resolve host",
        CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE => c"Unexpected response from server",
        CassError::CASS_ERROR_LIB_REQUEST_QUEUE_FULL => c"The request queue is full",
        CassError::CASS_ERROR_LIB_NO_AVAILABLE_IO_THREAD => c"No available IO threads",
        CassError::CASS_ERROR_LIB_WRITE_ERROR => c"Write error",
        CassError::CASS_ERROR_LIB_NO_HOSTS_AVAILABLE => c"No hosts available",
        CassError::CASS_ERROR_LIB_INDEX_OUT_OF_BOUNDS => c"Index out of bounds",
        CassError::CASS_ERROR_LIB_INVALID_ITEM_COUNT => c"Invalid item count",
        CassError::CASS_ERROR_LIB_INVALID_VALUE_TYPE => c"Invalid value type",
        CassError::CASS_ERROR_LIB_REQUEST_TIMED_OUT => c"Request timed out",
        CassError::CASS_ERROR_LIB_UNABLE_TO_SET_KEYSPACE => c"Unable to set keyspace",
        CassError::CASS_ERROR_LIB_CALLBACK_ALREADY_SET => c"Callback already set",
        CassError::CASS_ERROR_LIB_INVALID_STATEMENT_TYPE => c"Invalid statement type",
        CassError::CASS_ERROR_LIB_NAME_DOES_NOT_EXIST => c"No value or column for name",
        CassError::CASS_ERROR_LIB_UNABLE_TO_DETERMINE_PROTOCOL => {
            c"Unable to find supported protocol version"
        }
        CassError::CASS_ERROR_LIB_NULL_VALUE => c"NULL value specified",
        CassError::CASS_ERROR_LIB_NOT_IMPLEMENTED => c"Not implemented",
        CassError::CASS_ERROR_LIB_UNABLE_TO_CONNECT => c"Unable to connect",
        CassError::CASS_ERROR_LIB_UNABLE_TO_CLOSE => c"Unable to close",
        CassError::CASS_ERROR_LIB_NO_PAGING_STATE => c"No paging state",
        CassError::CASS_ERROR_LIB_PARAMETER_UNSET => c"Parameter unset",
        CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE => c"Invalid error result type",
        CassError::CASS_ERROR_LIB_INVALID_FUTURE_TYPE => c"Invalid future type",
        CassError::CASS_ERROR_LIB_INTERNAL_ERROR => c"Internal error",
        CassError::CASS_ERROR_LIB_INVALID_CUSTOM_TYPE => c"Invalid custom type",
        CassError::CASS_ERROR_LIB_INVALID_DATA => c"Invalid data",
        CassError::CASS_ERROR_LIB_NOT_ENOUGH_DATA => c"Not enough data",
        CassError::CASS_ERROR_LIB_INVALID_STATE => c"Invalid state",
        CassError::CASS_ERROR_LIB_NO_CUSTOM_PAYLOAD => c"No custom payload",
        CassError::CASS_ERROR_LIB_EXECUTION_PROFILE_INVALID => {
            c"Invalid execution profile specified"
        }
        CassError::CASS_ERROR_LIB_NO_TRACING_ID => c"No tracing ID",
        CassError::CASS_ERROR_SERVER_SERVER_ERROR => c"Server error",
        CassError::CASS_ERROR_SERVER_PROTOCOL_ERROR => c"Protocol error",
        CassError::CASS_ERROR_SERVER_BAD_CREDENTIALS => c"Bad credentials",
        CassError::CASS_ERROR_SERVER_UNAVAILABLE => c"Unavailable",
        CassError::CASS_ERROR_SERVER_OVERLOADED => c"Overloaded",
        CassError::CASS_ERROR_SERVER_IS_BOOTSTRAPPING => c"Is bootstrapping",
        CassError::CASS_ERROR_SERVER_TRUNCATE_ERROR => c"Truncate error",
        CassError::CASS_ERROR_SERVER_WRITE_TIMEOUT => c"Write timeout",
        CassError::CASS_ERROR_SERVER_READ_TIMEOUT => c"Read timeout",
        CassError::CASS_ERROR_SERVER_READ_FAILURE => c"Read failure",
        CassError::CASS_ERROR_SERVER_FUNCTION_FAILURE => c"Function failure",
        CassError::CASS_ERROR_SERVER_WRITE_FAILURE => c"Write failure",
        CassError::CASS_ERROR_SERVER_SYNTAX_ERROR => c"Syntax error",
        CassError::CASS_ERROR_SERVER_UNAUTHORIZED => c"Unauthorized",
        CassError::CASS_ERROR_SERVER_INVALID_QUERY => c"Invalid query",
        CassError::CASS_ERROR_SERVER_CONFIG_ERROR => c"Configuration error",
        CassError::CASS_ERROR_SERVER_ALREADY_EXISTS => c"Already exists",
        CassError::CASS_ERROR_SERVER_UNPREPARED => c"Unprepared",
        CassError::CASS_ERROR_SSL_INVALID_CERT => c"Unable to load certificate",
        CassError::CASS_ERROR_SSL_INVALID_PRIVATE_KEY => c"Unable to load private key",
        CassError::CASS_ERROR_SSL_NO_PEER_CERT => c"No peer certificate",
        CassError::CASS_ERROR_SSL_INVALID_PEER_CERT => c"Invalid peer certificate",
        CassError::CASS_ERROR_SSL_IDENTITY_MISMATCH => {
            c"Certificate does not match host or IP address"
        }
        CassError::CASS_ERROR_SSL_PROTOCOL_ERROR => c"Protocol error",
        CassError::CASS_ERROR_SSL_CLOSED => c"Connection closed",
        _ => c"",
    };

    CassStrNulTerminated::from_cstr(desc)
}

#[cfg(test)]
mod tests {
    use std::ffi::c_char;
    use std::sync::Arc;

    use scylla::errors::{ClientRoutesMetadataError, NextPageError, TypeCheckError};

    use super::*;

    type StrAccessor = unsafe extern "C" fn(
        CassBorrowedSharedPtr<CassErrorResult, CConst>,
        *mut *const c_char,
        *mut size_t,
    ) -> CassError;

    fn db_error_result(db_error: DbError) -> Arc<CassErrorResult> {
        Arc::new(CassErrorResult::Execution(
            ExecutionError::LastAttemptError(RequestAttemptError::DbError(
                db_error,
                "reason".to_owned(),
            )),
        ))
    }

    /// Calls an accessor that returns a string, and copies the string.
    fn read_str(
        accessor: StrAccessor,
        error_result: &Arc<CassErrorResult>,
    ) -> Result<String, CassError> {
        let mut ptr: *const c_char = std::ptr::null();
        let mut len: size_t = 0;
        let code = unsafe { accessor(ArcFFI::as_ptr(error_result), &mut ptr, &mut len) };
        if code != CassError::CASS_OK {
            return Err(code);
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize) };
        Ok(std::str::from_utf8(bytes).unwrap().to_owned())
    }

    fn read_arg_type(
        error_result: &Arc<CassErrorResult>,
        index: size_t,
    ) -> Result<String, CassError> {
        let mut ptr: *const c_char = std::ptr::null();
        let mut len: size_t = 0;
        let code = unsafe {
            cass_error_result_arg_type(ArcFFI::as_ptr(error_result), index, &mut ptr, &mut len)
        };
        if code != CassError::CASS_OK {
            return Err(code);
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize) };
        Ok(std::str::from_utf8(bytes).unwrap().to_owned())
    }

    // A `_` arm caught the errors of the next four tests and gave a wrong
    // result for them:
    // - `CASS_ERROR_LAST_ENTRY` as the code. It is the end marker of
    //   `CassError` and not an error code: `cass_error_desc()` gives "" for it.
    // - The defaults of the `cass_error_result_*` accessors for a server error
    //   inside another error, although `cass_error_result_code()` gave its code.
    // Each test asserts the correct result.

    #[test]
    fn test_illegal_session_config_error_code() {
        let error = NewSessionError::IllegalConfig("bad config".into());
        assert_eq!(error.to_cass_error(), CassError::CASS_ERROR_LIB_BAD_PARAMS);
    }

    #[test]
    fn test_bad_client_routes_metadata_error_code() {
        let error = MetadataError::ClientRoutes(ClientRoutesMetadataError::InvalidPortValue {
            port: -1,
            is_tls: false,
        });
        assert_eq!(
            error.to_cass_error(),
            CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
        );
    }

    #[test]
    fn test_metadata_page_type_check_error_code() {
        let error = NextRowError::NextPageError(NextPageError::TypeCheckError(
            TypeCheckError::new(std::fmt::Error),
        ));
        assert_eq!(
            error.to_cass_error(),
            CassError::CASS_ERROR_LIB_UNEXPECTED_RESPONSE
        );
    }

    #[test]
    fn test_db_error_inside_prepare_error_gives_code_and_details() {
        // A PREPARE cannot get a `ReadTimeout` in practice, but the test needs a
        // server error that has fields.
        let error_result = Arc::new(CassErrorResult::Execution(ExecutionError::PrepareError(
            PrepareError::AllAttemptsFailed {
                first_attempt: RequestAttemptError::DbError(
                    DbError::ReadTimeout {
                        consistency: Consistency::LocalQuorum,
                        received: 1,
                        required: 2,
                        data_present: false,
                    },
                    "reason".to_owned(),
                ),
            },
        )));
        let ptr = || ArcFFI::as_ptr(&error_result);
        unsafe {
            assert_eq!(
                cass_error_result_code(ptr()),
                CassError::CASS_ERROR_SERVER_READ_TIMEOUT
            );
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_LOCAL_QUORUM
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 2);
            assert_eq!(cass_error_result_data_present(ptr()), cass_false);
        }
    }

    #[test]
    fn test_error_result_accessors_read_db_error_fields() {
        let invalid_type = Err(CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE);

        let read_failure = db_error_result(DbError::ReadFailure {
            consistency: Consistency::Quorum,
            received: 1,
            required: 2,
            numfailures: 3,
            data_present: true,
        });
        let ptr = || ArcFFI::as_ptr(&read_failure);
        unsafe {
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_QUORUM
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 2);
            assert_eq!(cass_error_result_num_failures(ptr()), 3);
            assert_eq!(cass_error_result_data_present(ptr()), cass_true);
            assert_eq!(
                cass_error_result_write_type(ptr()),
                CassWriteType::CASS_WRITE_TYPE_UNKNOWN
            );
        }

        // For `Unavailable`, the received responses are the alive nodes.
        let unavailable = db_error_result(DbError::Unavailable {
            consistency: Consistency::One,
            required: 3,
            alive: 1,
        });
        let ptr = || ArcFFI::as_ptr(&unavailable);
        unsafe {
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_ONE
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 3);
            assert_eq!(cass_error_result_num_failures(ptr()), -1);
            assert_eq!(cass_error_result_data_present(ptr()), cass_false);
        }

        let read_timeout = db_error_result(DbError::ReadTimeout {
            consistency: Consistency::LocalQuorum,
            received: 1,
            required: 2,
            data_present: true,
        });
        let ptr = || ArcFFI::as_ptr(&read_timeout);
        unsafe {
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_LOCAL_QUORUM
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 2);
            assert_eq!(cass_error_result_num_failures(ptr()), -1);
            assert_eq!(cass_error_result_data_present(ptr()), cass_true);
            assert_eq!(
                cass_error_result_write_type(ptr()),
                CassWriteType::CASS_WRITE_TYPE_UNKNOWN
            );
        }

        let write_timeout = db_error_result(DbError::WriteTimeout {
            consistency: Consistency::All,
            received: 1,
            required: 2,
            write_type: WriteType::Batch,
        });
        let ptr = || ArcFFI::as_ptr(&write_timeout);
        unsafe {
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_ALL
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 2);
            assert_eq!(
                cass_error_result_write_type(ptr()),
                CassWriteType::CASS_WRITE_TYPE_BATCH
            );
            assert_eq!(cass_error_result_num_failures(ptr()), -1);
            assert_eq!(cass_error_result_data_present(ptr()), cass_false);
        }

        let write_failure = db_error_result(DbError::WriteFailure {
            consistency: Consistency::EachQuorum,
            received: 1,
            required: 2,
            numfailures: 3,
            write_type: WriteType::Simple,
        });
        let ptr = || ArcFFI::as_ptr(&write_failure);
        unsafe {
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_EACH_QUORUM
            );
            assert_eq!(cass_error_result_responses_received(ptr()), 1);
            assert_eq!(cass_error_result_responses_required(ptr()), 2);
            assert_eq!(cass_error_result_num_failures(ptr()), 3);
            assert_eq!(cass_error_result_data_present(ptr()), cass_false);
            assert_eq!(
                cass_error_result_write_type(ptr()),
                CassWriteType::CASS_WRITE_TYPE_SIMPLE
            );
        }

        let already_exists = db_error_result(DbError::AlreadyExists {
            keyspace: "ks".to_owned(),
            table: "tbl".to_owned(),
        });
        assert_eq!(
            read_str(cass_error_result_keyspace, &already_exists),
            Ok("ks".to_owned())
        );
        assert_eq!(
            read_str(cass_error_result_table, &already_exists),
            Ok("tbl".to_owned())
        );
        assert_eq!(
            read_str(cass_error_result_function, &already_exists),
            invalid_type
        );
        assert_eq!(
            unsafe { cass_error_num_arg_types(ArcFFI::as_ptr(&already_exists)) },
            0
        );

        let function_failure = db_error_result(DbError::FunctionFailure {
            keyspace: "ks".to_owned(),
            function: "f".to_owned(),
            arg_types: vec!["int".to_owned(), "text".to_owned()],
        });
        assert_eq!(
            read_str(cass_error_result_keyspace, &function_failure),
            Ok("ks".to_owned())
        );
        assert_eq!(
            read_str(cass_error_result_table, &function_failure),
            invalid_type
        );
        assert_eq!(
            read_str(cass_error_result_function, &function_failure),
            Ok("f".to_owned())
        );
        assert_eq!(
            unsafe { cass_error_num_arg_types(ArcFFI::as_ptr(&function_failure)) },
            2
        );
        assert_eq!(read_arg_type(&function_failure, 1), Ok("text".to_owned()));
        assert_eq!(
            read_arg_type(&function_failure, 2),
            Err(CassError::CASS_ERROR_LIB_INDEX_OUT_OF_BOUNDS)
        );
    }

    #[test]
    fn test_error_result_accessors_give_defaults_without_db_error_fields() {
        let invalid_type = Err(CassError::CASS_ERROR_LIB_INVALID_ERROR_RESULT_TYPE);
        let error_results = [
            // A server error without fields.
            db_error_result(DbError::SyntaxError),
            // A client-side error of the last attempt.
            Arc::new(CassErrorResult::Execution(
                ExecutionError::LastAttemptError(RequestAttemptError::UnableToAllocStreamId),
            )),
            // An execution error that is not an error of the last attempt.
            Arc::new(CassErrorResult::Execution(ExecutionError::EmptyPlan)),
        ];

        for error_result in &error_results {
            let ptr = || ArcFFI::as_ptr(error_result);
            unsafe {
                assert_eq!(
                    cass_error_result_consistency(ptr()),
                    CassConsistency::CASS_CONSISTENCY_UNKNOWN
                );
                assert_eq!(cass_error_result_responses_received(ptr()), -1);
                assert_eq!(cass_error_result_responses_required(ptr()), -1);
                assert_eq!(cass_error_result_num_failures(ptr()), -1);
                assert_eq!(cass_error_result_data_present(ptr()), cass_false);
                assert_eq!(
                    cass_error_result_write_type(ptr()),
                    CassWriteType::CASS_WRITE_TYPE_UNKNOWN
                );
                assert_eq!(cass_error_num_arg_types(ptr()), 0);
            }
            assert_eq!(
                read_str(cass_error_result_keyspace, error_result),
                invalid_type
            );
            assert_eq!(
                read_str(cass_error_result_table, error_result),
                invalid_type
            );
            assert_eq!(
                read_str(cass_error_result_function, error_result),
                invalid_type
            );
            assert_eq!(read_arg_type(error_result, 0), invalid_type);
        }
    }

    #[test]
    fn test_metadata_refresh_error_gives_client_code_without_details() {
        // The driver gives `ExecutionError::MetadataError` only when the
        // metadata refresh after a schema change fails. In this error, a server
        // error is always inside a `MetadataFetchError` or a
        // `ConnectionSetupRequestError`. Both are `#[non_exhaustive]` structs
        // that have no public constructor, so a unit test cannot build them.
        // Thus the test uses a connection pool error.
        let error_result = Arc::new(CassErrorResult::Execution(ExecutionError::MetadataError(
            MetadataError::ConnectionPoolError(ConnectionPoolError::Initializing),
        )));
        let ptr = || ArcFFI::as_ptr(&error_result);
        unsafe {
            assert_eq!(
                cass_error_result_code(ptr()),
                CassError::CASS_ERROR_LIB_INVALID_STATE
            );
            assert_eq!(
                cass_error_result_consistency(ptr()),
                CassConsistency::CASS_CONSISTENCY_UNKNOWN
            );
            assert_eq!(cass_error_result_responses_received(ptr()), -1);
        }
    }
}
