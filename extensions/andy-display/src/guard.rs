//! Hard security invariant for seamless Android window embedding on `refphone`.
//!
//! Android `FLAG_SECURE` and sensitive banking/credential windows require strict display isolation
//! surfaces; `FLAG_SECURE` windows and VoLTE/biometric overlays must also stay on primary
//! physical display 0. This guard is fail-closed and enforced before any `VirtualDisplay`
//! creation or frame attachment.

use serde::{Deserialize, Serialize};

pub const BANKING_AND_CREDENTIAL_PREFIXES: &[&str] = &[
    "com.example.bank.",
    "com.example.bank.",
    "com.example.egov",
    "com.example.eid.",
    "com.example.esign.",
    "com.pingidentity.",
    "prod.com.pingidentity.",
    "com.google.android.apps.authenticator2",
    "com.google.android.apps.walletnfcrel",
    "com.paypal.android.",
    "com.microsoft.windowsintune.",
    "com.github.android",
    "com.azure.authenticator",
    "com.okta.android.auth",
    "com.duosecurity.duomobile",
    "com.beemdevelopment.aegis",
    "org.fedorahosted.freeotp",
    "com.bitwarden.",
    "com.x8bit.bitwarden",
    "com.kunzisoft.keepass",
    "org.keepassdx",
    "com.onepassword.",
    "com.dashlane.",
    "com.lastpass.",
    "com.proton.pass",
    "com.android.settings.biometrics",
    "com.android.systemui.biometrics",
];

pub const TELEPHONY_AND_CALL_PREFIXES: &[&str] = &[
    "com.android.dialer",
    "com.android.server.telecom",
    "com.android.incallui",
    "com.google.android.dialer",
    "com.example.oem.dialer",
    "com.android.dialer",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockReason {
    ProtectedBankingOrCredentialPackage(String),
    FlagSecureWindow,
    VoLteOrTelephonyCallScreen(String),
    BiometricOrLockscreenSurface,
    EmptyPackageName,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmbeddingDecision {
    AllowVirtualDisplay,
    /// Must open natively on physical primary display 0 (never on a VirtualDisplay).
    FallbackToPrimaryNativeDisplay {
        reason: BlockReason,
        target_display_id: i32,
    },
}

#[derive(Debug, Clone)]
pub struct WindowEmbedRequest {
    pub package_name: String,
    pub is_flag_secure: bool,
    pub is_biometric_or_keyguard: bool,
    pub is_active_voice_call: bool,
}

#[derive(Debug, Default, Clone)]
pub struct WindowEmbeddingGuard {
    extra_blocked_prefixes: Vec<String>,
}

impl WindowEmbeddingGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_extra_blocked(mut self, prefixes: Vec<String>) -> Self {
        self.extra_blocked_prefixes = prefixes;
        self
    }

    pub fn evaluate(&self, req: &WindowEmbedRequest) -> EmbeddingDecision {
        let pkg = req.package_name.trim();
        if pkg.is_empty() {
            return EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason: BlockReason::EmptyPackageName,
                target_display_id: 0,
            };
        }
        if req.is_flag_secure {
            return EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason: BlockReason::FlagSecureWindow,
                target_display_id: 0,
            };
        }
        if req.is_biometric_or_keyguard {
            return EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason: BlockReason::BiometricOrLockscreenSurface,
                target_display_id: 0,
            };
        }
        if req.is_active_voice_call || matches_any_prefix(pkg, TELEPHONY_AND_CALL_PREFIXES) {
            return EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason: BlockReason::VoLteOrTelephonyCallScreen(pkg.to_string()),
                target_display_id: 0,
            };
        }
        if matches_any_prefix(pkg, BANKING_AND_CREDENTIAL_PREFIXES)
            || self
                .extra_blocked_prefixes
                .iter()
                .any(|p| pkg == p.trim_end_matches('.') || pkg.starts_with(p.as_str()))
        {
            return EmbeddingDecision::FallbackToPrimaryNativeDisplay {
                reason: BlockReason::ProtectedBankingOrCredentialPackage(pkg.to_string()),
                target_display_id: 0,
            };
        }
        EmbeddingDecision::AllowVirtualDisplay
    }
}

fn matches_any_prefix(pkg: &str, prefixes: &[&str]) -> bool {
    prefixes
        .iter()
        .any(|p| pkg == p.trim_end_matches('.') || pkg.starts_with(p))
}
