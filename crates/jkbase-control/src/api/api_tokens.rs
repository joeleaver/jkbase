//! Replacing the token a client is signed in with.

use super::*;

/// The id of the token a request came with, beside its [`Tenant`].
#[derive(Clone)]
pub(super) struct TokenId(pub(super) String);

/// `POST /me/token/replace`: a new token in place of the one this request came with, which ends
/// when the new one is first used (`store/token_replace.rs`). Until then the caller can ask again.
/// `POST /me/token` makes one more token and ends none.
pub(super) async fn replace_token(
    State(state): State<Arc<AppState>>,
    Extension(TokenId(old)): Extension<TokenId>,
) -> Response {
    let token = auth::generate_token();
    let made = auth::hash_token(&token).and_then(|hash| state.store.replace_api_token(&old, hash));
    match made {
        Ok(true) => Json(serde_json::json!({ "token": token })).into_response(),
        // Replaced between this request's sign-in and now.
        Ok(false) => {
            let error = "invalid token".to_string();
            (StatusCode::UNAUTHORIZED, Json(ErrorResponse { error })).into_response()
        }
        Err(e) => internal_error(e),
    }
}
