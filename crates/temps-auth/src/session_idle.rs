// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ending a console session after a period without use
//! (`session_idle_minutes`), and the other rule every request of a session is
//! checked against (`require_mfa_for_all_users`).
//!
//! A session's last use is written at most once per [`LAST_SEEN_INTERVAL`],
//! never on every request: the request already read the row, so whether a
//! write is due is known without another read. That keeps it in the database,
//! where every process that checks the session sees the same time.
//!
//! An open console page keeps asking the server for news with nobody in front
//! of it. The console marks those requests ([`BACKGROUND_HEADER`]), and they
//! do not count as use. The mark can only shorten a session, never extend it,
//! so it needs no trust in whoever sends it.

use axum::http::{header, HeaderMap};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter};
use temps_entities::sessions;

/// Set by the console on a request no person asked for.
pub const BACKGROUND_HEADER: &str = "x-temps-background";

/// The least time between two writes of one session's last use. Well below
/// the shortest idle limit, so a session in use never looks idle.
pub(crate) const LAST_SEEN_INTERVAL: Duration = Duration::seconds(60);

/// Whether a request shows that somebody is using the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUse {
    Person,
    /// A page refreshing itself, or a stream it (re)opened: checked like any
    /// other request, but it does not keep the session alive.
    Background,
}

impl SessionUse {
    pub fn of(headers: &HeaderMap) -> Self {
        let streams = headers
            .get(header::ACCEPT)
            .and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/event-stream"));
        if headers.contains_key(BACKGROUND_HEADER)
            || headers.contains_key(header::UPGRADE)
            || streams
        {
            Self::Background
        } else {
            Self::Person
        }
    }
}

/// The settings a session is checked against on every request.
#[derive(Debug, Clone, Copy, Default, PartialEq, FromQueryResult)]
pub(crate) struct SessionRules {
    pub second_factor_for_everybody: bool,
    /// As stored, which a hand-edited row may hold out of range.
    idle_minutes: Option<f64>,
}

impl SessionRules {
    /// How long a session may go unused, or `None` for no limit.
    pub fn idle_limit(&self) -> Option<Duration> {
        let minutes = self.idle_minutes?.clamp(
            f64::from(temps_config::SESSION_IDLE_MINUTES_MIN),
            f64::from(temps_config::SESSION_IDLE_MINUTES_MAX),
        );
        Some(Duration::minutes(minutes as i64))
    }
}

/// Reads only the values it needs rather than the whole settings document,
/// because it runs on every request a session makes. A value of the wrong
/// type is the shortest limit, never "no limit".
pub(crate) async fn session_rules_on<C: ConnectionTrait>(
    conn: &C,
) -> Result<SessionRules, sea_orm::DbErr> {
    Ok(
        SessionRules::find_by_statement(sea_orm::Statement::from_string(
            conn.get_database_backend(),
            "SELECT COALESCE(data::jsonb -> 'require_mfa_for_all_users' = 'true'::jsonb, false) \
                AS second_factor_for_everybody, \
                CASE COALESCE(jsonb_typeof(data::jsonb -> 'session_idle_minutes'), 'null') \
                  WHEN 'null' THEN NULL \
                  WHEN 'number' THEN (data::jsonb ->> 'session_idle_minutes')::double precision \
                  ELSE 0 \
                END AS idle_minutes \
         FROM settings WHERE id = 1",
        ))
        .one(conn)
        .await?
        .unwrap_or_default(),
    )
}

/// Note that `session` is in use, unless that was noted a moment ago.
///
/// Requests arrive in bursts; the condition on the stored time makes all but
/// the first of them write nothing. A failure only risks the session looking
/// idle too early, so it is logged and the request goes on.
pub(crate) async fn note_use<C: ConnectionTrait>(
    conn: &C,
    session: &sessions::Model,
    now: DateTime<Utc>,
) {
    let due = now - LAST_SEEN_INTERVAL;
    if session.last_seen_at > due {
        return;
    }
    let written = sessions::Entity::update_many()
        .col_expr(
            sessions::Column::LastSeenAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(sessions::Column::Id.eq(session.id))
        .filter(sessions::Column::LastSeenAt.lte(due))
        .exec(conn)
        .await;
    if let Err(error) = written {
        tracing::warn!(
            session_id = session.id,
            user_id = session.user_id,
            %error,
            "Could not record that a session is in use; it may end as idle too early"
        );
    }
}

/// Delete `session_id` if it is still unused since before `cutoff`.
pub(crate) async fn end_idle_session<C: ConnectionTrait>(
    conn: &C,
    session_id: i32,
    cutoff: DateTime<Utc>,
) -> Result<bool, sea_orm::DbErr> {
    let deleted = sessions::Entity::delete_many()
        .filter(sessions::Column::Id.eq(session_id))
        .filter(sessions::Column::LastSeenAt.lte(cutoff))
        .exec(conn)
        .await?
        .rows_affected;
    Ok(deleted > 0)
}

/// Delete every session unused for longer than the limit, and return how
/// many. The check on each request already refuses them; this also ends what
/// refers to a session without making a request with it.
pub(crate) async fn end_idle_sessions<C: ConnectionTrait>(conn: &C) -> Result<u64, sea_orm::DbErr> {
    let Some(limit) = session_rules_on(conn).await?.idle_limit() else {
        return Ok(0);
    };
    Ok(sessions::Entity::delete_many()
        .filter(sessions::Column::MfaPending.eq(false))
        .filter(sessions::Column::LastSeenAt.lte(Utc::now() - limit))
        .exec(conn)
        .await?
        .rows_affected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_test_support::{auth_state, insert_user, router, send_with_headers};
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection};
    use std::sync::Arc;
    use temps_test_utils::TestDatabase;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    axum::http::HeaderName::try_from(*name).unwrap(),
                    value.parse().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn a_page_refreshing_itself_is_not_somebody_using_it() {
        assert_eq!(SessionUse::of(&headers(&[])), SessionUse::Person);
        assert_eq!(
            SessionUse::of(&headers(&[("accept", "application/json")])),
            SessionUse::Person
        );
        for background in [
            ("x-temps-background", "1"),
            ("accept", "text/event-stream"),
            ("upgrade", "websocket"),
        ] {
            assert_eq!(
                SessionUse::of(&headers(&[background])),
                SessionUse::Background,
                "{background:?}"
            );
        }
    }

    #[test]
    fn a_limit_out_of_range_is_brought_into_it() {
        let limit = |idle_minutes| {
            SessionRules {
                idle_minutes,
                ..Default::default()
            }
            .idle_limit()
        };
        assert_eq!(limit(None), None);
        assert_eq!(limit(Some(0.0)), Some(Duration::minutes(5)));
        assert_eq!(limit(Some(30.0)), Some(Duration::minutes(30)));
        assert_eq!(limit(Some(1e12)), Some(Duration::days(7)));
    }

    struct Fixture {
        _test_db: TestDatabase,
        db: Arc<DatabaseConnection>,
        state: Arc<crate::AuthState>,
        app: axum::Router,
    }

    impl Fixture {
        async fn new(settings: serde_json::Value) -> Option<Self> {
            let test_db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("Docker not available, skipping test: {error}");
                    return None;
                }
                Err(error) => panic!("test database setup failed: {error}"),
            };
            let db = test_db.db.clone();
            temps_entities::settings::ActiveModel {
                id: Set(1),
                data: Set(settings),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
            let state = auth_state(db.clone());
            state.user_service.initialize_roles().await.unwrap();
            let app = router(state.clone(), db.clone());
            Some(Self {
                _test_db: test_db,
                db,
                state,
                app,
            })
        }

        /// A session last used `minutes` ago: its cookie and its id.
        async fn session(&self, user_id: i32, minutes: i64) -> (String, i32) {
            let cookie = crate::http_test_support::session_cookie(&self.state, user_id).await;
            let newest = {
                use sea_orm::QueryOrder;
                sessions::Entity::find()
                    .filter(sessions::Column::UserId.eq(user_id))
                    .order_by_desc(sessions::Column::Id)
                    .one(self.db.as_ref())
                    .await
                    .unwrap()
                    .unwrap()
            };
            let id = newest.id;
            let mut row: sessions::ActiveModel = newest.into();
            row.last_seen_at = Set(Utc::now() - Duration::minutes(minutes));
            row.update(self.db.as_ref()).await.unwrap();
            (cookie, id)
        }

        async fn get(&self, cookie: &str, extra: &[(&str, &str)]) -> StatusCode {
            let mut request = vec![("cookie", cookie)];
            request.extend_from_slice(extra);
            send_with_headers(&self.app, "GET", "/user/me", &request, None)
                .await
                .0
        }

        async fn idle_for(&self, session_id: i32) -> Option<Duration> {
            sessions::Entity::find_by_id(session_id)
                .one(self.db.as_ref())
                .await
                .unwrap()
                .map(|row| Utc::now() - row.last_seen_at)
        }
    }

    #[tokio::test]
    async fn an_unused_session_ends_and_one_in_use_does_not() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "idle@example.test").await;
        let (idle, idle_id) = fx.session(user.id, 31).await;
        let (in_use, in_use_id) = fx.session(user.id, 29).await;

        assert_eq!(fx.get(&idle, &[]).await, StatusCode::UNAUTHORIZED);
        assert!(
            fx.idle_for(idle_id).await.is_none(),
            "ended for good, so raising the limit does not bring it back"
        );
        assert_eq!(fx.get(&in_use, &[]).await, StatusCode::OK);
        let idle_for = fx.idle_for(in_use_id).await.unwrap();
        assert!(idle_for < Duration::minutes(1), "{idle_for}");
    }

    #[tokio::test]
    async fn a_page_refreshing_itself_does_not_keep_the_session_alive() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "background@example.test").await;
        let (cookie, id) = fx.session(user.id, 20).await;
        let background = [(BACKGROUND_HEADER, "1")];
        assert_eq!(fx.get(&cookie, &background).await, StatusCode::OK);
        assert!(fx.idle_for(id).await.unwrap() > Duration::minutes(19));

        // The mark does not get a request past the limit either.
        let (expired, _) = fx.session(user.id, 31).await;
        assert_eq!(
            fx.get(&expired, &background).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn without_a_limit_nothing_ends_and_use_is_still_recorded() {
        let Some(fx) = Fixture::new(serde_json::json!({})).await else {
            return;
        };
        let user = insert_user(&fx.db, "no-limit@example.test").await;
        let (cookie, id) = fx.session(user.id, 60 * 24 * 3).await;
        assert_eq!(end_idle_sessions(fx.db.as_ref()).await.unwrap(), 0);
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        assert!(fx.idle_for(id).await.unwrap() < Duration::minutes(1));
    }

    /// The row says it was used a moment ago, so a second request writes
    /// nothing: the stored time does not move.
    #[tokio::test]
    async fn use_is_written_at_most_once_a_minute() {
        let Some(fx) = Fixture::new(serde_json::json!({})).await else {
            return;
        };
        let user = insert_user(&fx.db, "burst@example.test").await;
        let (cookie, id) = fx.session(user.id, 5).await;
        assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        let stored = || async {
            sessions::Entity::find_by_id(id)
                .one(fx.db.as_ref())
                .await
                .unwrap()
                .unwrap()
                .last_seen_at
        };
        let first = stored().await;
        for _ in 0..3 {
            assert_eq!(fx.get(&cookie, &[]).await, StatusCode::OK);
        }
        assert_eq!(stored().await, first);
    }

    #[tokio::test]
    async fn the_sweep_ends_idle_sessions_only() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": 30 })).await else {
            return;
        };
        let user = insert_user(&fx.db, "sweep@example.test").await;
        let (_, idle_id) = fx.session(user.id, 45).await;
        let (_, in_use_id) = fx.session(user.id, 10).await;
        assert_eq!(end_idle_sessions(fx.db.as_ref()).await.unwrap(), 1);
        assert!(fx.idle_for(idle_id).await.is_none());
        assert!(fx.idle_for(in_use_id).await.is_some());
    }

    /// A limit that is not a number must not read as "no limit".
    #[tokio::test]
    async fn an_unreadable_limit_is_the_shortest_one() {
        let Some(fx) = Fixture::new(serde_json::json!({ "session_idle_minutes": "30" })).await
        else {
            return;
        };
        assert_eq!(
            session_rules_on(fx.db.as_ref()).await.unwrap().idle_limit(),
            Some(Duration::minutes(5))
        );
    }
}
