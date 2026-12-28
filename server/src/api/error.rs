use crate::error::Error;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use filetag_shared::ErrorBody;

/// Wraps [`Error`] so handlers can use `?`; renders generic messages only.
#[derive(Debug)]
pub struct ApiError(pub Error);

pub type ApiResult<T> = Result<T, ApiError>;

impl<E: Into<Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

pub fn error_response(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(ErrorBody {
            error: msg.to_string(),
        }),
    )
        .into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        use StatusCode as S;
        match self.0 {
            Error::NotFound => error_response(S::NOT_FOUND, "not found"),
            Error::Invalid(m) => error_response(S::BAD_REQUEST, &m),
            Error::Conflict(m) => error_response(S::CONFLICT, &m),
            Error::Forbidden(m) => error_response(S::FORBIDDEN, &m),
            Error::Unauthorized => error_response(S::UNAUTHORIZED, "unauthorized"),
            Error::InvalidCredentials => error_response(S::UNAUTHORIZED, "invalid credentials"),
            Error::Locked => {
                error_response(S::TOO_MANY_REQUESTS, "too many attempts, try again later")
            }
            Error::Busy => error_response(S::TOO_MANY_REQUESTS, "rate limit exceeded"),
            Error::Moving => error_response(S::SERVICE_UNAVAILABLE, filetag_shared::MOVING),
            Error::NotAnswering => {
                error_response(S::SERVICE_UNAVAILABLE, filetag_shared::NOT_ANSWERING)
            }
            Error::PathEscape => error_response(S::BAD_REQUEST, "invalid path"),
            Error::IsDir => error_response(S::BAD_REQUEST, "is a directory"),
            // Common with a container user that does not own the library.
            Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::warn!("the server may not access a file: {e}");
                error_response(S::FORBIDDEN, "the server has no permission to read this")
            }
            // Somebody else deleted what this is about after it was looked up.
            Error::Db(e) if crate::db::is_dangling(&e) => {
                tracing::info!("gone meanwhile: {e}");
                error_response(S::NOT_FOUND, "not found")
            }
            // A search that was given up (`Db::read_within`), or whatever
            // else PostgreSQL would not go on with.
            Error::Db(e) if crate::db::ran_out(&e) => {
                tracing::warn!("reading took too long: {e}");
                error_response(S::SERVICE_UNAVAILABLE, "this took too long")
            }
            e @ (Error::Db(_) | Error::Io(_) | Error::Internal(_)) => {
                // Real cause stays in the server log (§7.2).
                tracing::error!("internal error: {e}");
                error_response(S::INTERNAL_SERVER_ERROR, "internal error")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_that_was_given_up_is_no_internal_error() {
        let given_up = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT);
        let e = rusqlite::Error::SqliteFailure(given_up, None);
        let r = ApiError(Error::Db(e)).into_response();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
