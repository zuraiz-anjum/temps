// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long a console session lasts, and who needs a second factor to get one.

use super::*;

/// Console session lifetime when none is configured: 7 days.
pub const DEFAULT_SESSION_LIFETIME_HOURS: u32 = 168;
/// Shortest configurable console session: one hour.
pub const SESSION_LIFETIME_HOURS_MIN: u32 = 1;
/// Longest configurable console session: 90 days.
pub const SESSION_LIFETIME_HOURS_MAX: u32 = 90 * 24;

pub(super) fn default_session_lifetime_hours() -> u32 {
    DEFAULT_SESSION_LIFETIME_HOURS
}

impl AppSettings {
    /// [`AppSettings::session_lifetime_hours`] within its allowed range, so a
    /// hand-edited row cannot issue sessions that never expire or expire at
    /// once.
    pub fn effective_session_lifetime_hours(&self) -> u32 {
        self.session_lifetime_hours
            .clamp(SESSION_LIFETIME_HOURS_MIN, SESSION_LIFETIME_HOURS_MAX)
    }

    /// Refuse a session lifetime outside its allowed range, naming it.
    pub fn validate_session_lifetime(&self) -> Result<(), String> {
        if (SESSION_LIFETIME_HOURS_MIN..=SESSION_LIFETIME_HOURS_MAX)
            .contains(&self.session_lifetime_hours)
        {
            Ok(())
        } else {
            Err(format!(
                "session_lifetime_hours must be between {SESSION_LIFETIME_HOURS_MIN} and \
                 {SESSION_LIFETIME_HOURS_MAX}; got {}",
                self.session_lifetime_hours
            ))
        }
    }

    /// Whether somebody needs a second factor to sign in.
    pub fn requires_mfa(&self, is_admin: bool) -> bool {
        self.require_mfa_for_all_users || (self.require_mfa_for_admins && is_admin)
    }

    /// Whether a password alone lets somebody without a second factor set one
    /// up while signing in.
    pub fn enrols_mfa_with_password(&self, is_admin: bool) -> bool {
        self.require_mfa_for_all_users && !self.forbids_mfa_setup_with_password(is_admin)
    }

    /// Whether somebody may never set up a second factor on the strength of
    /// a password alone: an administrator `require_mfa_for_admins` covers. A
    /// stolen administrator password would otherwise claim the factor.
    pub fn forbids_mfa_setup_with_password(&self, is_admin: bool) -> bool {
        self.require_mfa_for_admins && is_admin
    }
}
