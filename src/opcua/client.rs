//! Client / session construction and lifecycle.

use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, TryStreamExt};
use opcua::client::{Client, ClientBuilder, IdentityToken, Session, SessionPollResult};
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    ApplicationDescription, EndpointDescription, MessageSecurityMode, StatusCode, UserTokenPolicy,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::pki::StagedPki;
use crate::cli::{ConnectionArgs, SecurityModeArg, SecurityPolicyArg};
use crate::error::{Result, ScanError};

/// Application identity presented to servers.
const APP_NAME: &str = "opcua-scan";
const APP_URI: &str = "urn:opcua-scan";
const PRODUCT_URI: &str = "urn:opcua-scan";

/// An established, connected OPC UA session plus its lifecycle handles.
pub struct Connection {
    /// The active session. Cheaply cloneable (`Arc`).
    session: Arc<Session>,
    /// Background event loop task handle.
    event_loop: tokio::task::JoinHandle<opcua::types::StatusCode>,
    /// Endpoint that was connected to.
    endpoint: String,
    /// The client, retained for discovery (endpoint listing).
    client: Client,
    /// The staged tedge-dot trust list, kept for the session's lifetime.
    _pki: Option<StagedPki>,
}

/// Summary of server metadata gathered during `connect`.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    /// Server application URI.
    pub application_uri: String,
    /// Server product URI.
    pub product_uri: String,
    /// Server application name.
    pub application_name: String,
    /// Discovered endpoints.
    pub endpoints: Vec<EndpointSummary>,
}

/// Condensed endpoint description for display.
#[derive(Debug, Clone)]
pub struct EndpointSummary {
    /// Endpoint URL.
    pub url: String,
    /// Security policy URI (shortened to the policy name where possible).
    pub security_policy: String,
    /// Message security mode.
    pub security_mode: String,
    /// Security level (higher is more secure).
    pub security_level: u8,
    /// Supported user token types.
    pub user_tokens: Vec<String>,
}

impl Connection {
    /// Build a client and connect a session using the given connection args.
    pub async fn connect(args: &ConnectionArgs) -> Result<Self> {
        let endpoint = args
            .endpoint
            .clone()
            .ok_or_else(|| ScanError::InvalidArgument("an endpoint URL is required".into()))?;
        validate_endpoint(&endpoint)?;

        let (policy_arg, mode_arg) = args
            .effective_security()
            .map_err(ScanError::InvalidArgument)?;
        if policy_arg.is_deprecated() {
            warn!(
                policy = policy_arg.name(),
                "using a deprecated security policy (SHA-1)"
            );
        }
        let (client, pki) = build_client(args, policy_arg)?;
        let identity = resolve_identity(args)?;
        let (policy, mode) = (security_policy(policy_arg), security_mode(mode_arg));

        if matches!(identity, IdentityToken::UserName(..)) {
            check_password_protection(&client, &endpoint, policy, mode, args).await?;
        }

        let user_token_policy = match &identity {
            IdentityToken::Anonymous => UserTokenPolicy::anonymous(),
            _ => UserTokenPolicy::anonymous(),
        };

        debug!(endpoint = %endpoint, policy = policy.to_str(), "connecting");
        let endpoint_desc: EndpointDescription =
            (endpoint.as_str(), policy.to_str(), mode, user_token_policy).into();

        let mut client = client;
        let (session, event_loop) = client
            .connect_to_matching_endpoint(endpoint_desc, identity)
            .await
            .map_err(|e| ScanError::Connect {
                endpoint: endpoint.clone(),
                reason: e.to_string(),
            })?;

        let (events, mut attempts) = mpsc::unbounded_channel();
        let handle = tokio::spawn(drive(event_loop.enter(), events));

        // Wait for the connection, bounded by a sensible timeout so we don't
        // hang. A refusal that a retry cannot fix (an untrusted certificate,
        // a rejected identity) fails at once, with the server's reason.
        let connect_timeout = args.timeout.max(Duration::from_secs(5));
        let deadline = tokio::time::Instant::now() + connect_timeout;
        let mut last_failure = None;
        let failed = |code| ScanError::Connect {
            endpoint: endpoint.clone(),
            reason: failure_reason(code, pki.as_ref(), args),
        };
        loop {
            tokio::select! {
                attempt = attempts.recv() => match attempt {
                    Some(Attempt::Connected) => break,
                    Some(Attempt::Failed(code)) => {
                        debug!(status = %code, "connect attempt failed");
                        if is_permanent(code) {
                            handle.abort();
                            return Err(failed(code));
                        }
                        last_failure = Some(code);
                    }
                    ended @ (Some(Attempt::Ended(_)) | None) => {
                        let code = match ended {
                            Some(Attempt::Ended(code)) if code.is_bad() => Some(code),
                            _ => last_failure,
                        };
                        return Err(match code {
                            Some(code) => failed(code),
                            None => ScanError::Connect {
                                endpoint: endpoint.clone(),
                                reason: "session event loop terminated before connecting".into(),
                            },
                        });
                    }
                },
                _ = tokio::time::sleep_until(deadline) => {
                    handle.abort();
                    return Err(match last_failure {
                        Some(code) => ScanError::Connect {
                            endpoint: endpoint.clone(),
                            reason: format!(
                                "no session after {connect_timeout:?}; the last attempt failed: {}",
                                failure_reason(code, pki.as_ref(), args)
                            ),
                        },
                        None => ScanError::ConnectTimeout(connect_timeout),
                    });
                }
            }
        }

        info!(endpoint = %endpoint, "connected");
        Ok(Connection {
            session,
            event_loop: handle,
            endpoint,
            client,
            _pki: pki,
        })
    }

    /// Borrow the underlying session.
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// The endpoint URL this connection is bound to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Gather server metadata by reading endpoints from the server.
    pub async fn server_info(&self) -> Result<ServerInfo> {
        let endpoints = self
            .client
            .get_server_endpoints_from_url(self.endpoint.clone())
            .await
            .map_err(|e| ScanError::service("GetEndpoints", e.status()))?;

        let mut summaries = Vec::with_capacity(endpoints.len());
        let mut app: Option<ApplicationDescription> = None;
        for ep in &endpoints {
            if app.is_none() {
                app = Some(ep.server.clone());
            }
            summaries.push(EndpointSummary {
                url: ep.endpoint_url.to_string(),
                security_policy: shorten_policy_uri(ep.security_policy_uri.as_ref()),
                security_mode: security_mode_name(ep.security_mode),
                security_level: ep.security_level,
                user_tokens: ep
                    .user_identity_tokens
                    .as_ref()
                    .map(|tokens| {
                        tokens
                            .iter()
                            .map(|t| user_token_type_name(t.token_type))
                            .collect()
                    })
                    .unwrap_or_default(),
            });
        }

        let app = app.unwrap_or_default();
        Ok(ServerInfo {
            application_uri: app.application_uri.to_string(),
            product_uri: app.product_uri.to_string(),
            application_name: app.application_name.to_string(),
            endpoints: summaries,
        })
    }

    /// Cleanly disconnect the session and stop the event loop.
    pub async fn disconnect(self) {
        if let Err(e) = self.session.disconnect().await {
            warn!(error = %e, "error during disconnect");
        }
        self.event_loop.abort();
    }
}

/// What the session event loop reports while connecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Connected,
    Failed(StatusCode),
    /// The loop stopped: retries exhausted, or closed.
    Ended(StatusCode),
}

/// Run the session event loop, reporting connect attempts to `attempts`.
/// async-opcua's own `wait_for_connection` never learns why an attempt
/// failed, and keeps waiting after the retries are exhausted.
async fn drive(
    stream: impl Stream<Item = std::result::Result<SessionPollResult, StatusCode>>,
    attempts: mpsc::UnboundedSender<Attempt>,
) -> StatusCode {
    tokio::pin!(stream);
    loop {
        let attempt = match stream.try_next().await {
            Ok(Some(SessionPollResult::Reconnected(_))) => Attempt::Connected,
            Ok(Some(SessionPollResult::ReconnectFailed(code))) => Attempt::Failed(code),
            Ok(Some(_)) => continue,
            Ok(None) => {
                let _ = attempts.send(Attempt::Ended(StatusCode::Good));
                return StatusCode::Good;
            }
            Err(code) => {
                let _ = attempts.send(Attempt::Ended(code));
                return code;
            }
        };
        // Nobody listens once the connection is up; that is fine.
        let _ = attempts.send(attempt);
    }
}

/// A connect failure that retrying does not fix.
fn is_permanent(code: StatusCode) -> bool {
    let name = code.sub_code().name();
    name.starts_with("BadCertificate")
        || matches!(
            name,
            "BadSecurityChecksFailed"
                | "BadSecurityPolicyRejected"
                | "BadIdentityTokenInvalid"
                | "BadIdentityTokenRejected"
                | "BadUserAccessDenied"
        )
}

/// Why a connect attempt failed, with what to do about it.
fn failure_reason(code: StatusCode, pki: Option<&StagedPki>, args: &ConnectionArgs) -> String {
    let name = code.sub_code().name();
    if let Some(cert) = pki.and_then(StagedPki::rejected) {
        let subject = cert
            .common_name
            .map(|cn| format!("CN={cn}, "))
            .unwrap_or_default();
        let short = &cert.thumbprint[..cert.thumbprint.len().min(8)];
        let source = pki
            .map(StagedPki::source)
            .unwrap_or(std::path::Path::new(""));
        return format!(
            "the server certificate is not trusted ({name}; {subject}thumbprint {}); \
             trust it with `tedge-dot pki trust {short}`. opcua-scan reads {}/trusted/certs \
             and accepts only certificates pinned there, not ones issued by a trusted CA",
            cert.thumbprint,
            source.display()
        );
    }
    match name {
        "BadCertificateUntrusted" => format!(
            "the server certificate is not trusted ({name}); move it from the PKI \
             directory's rejected/ to trusted/, or pass --trust-server (insecure)"
        ),
        "BadSecurityChecksFailed" => {
            let whose = match &args.extras.certificate {
                Some((cert, _)) => format!("the certificate {}", cert.display()),
                None => "opcua-scan's application certificate".to_string(),
            };
            format!(
                "the server rejected the connection ({name}); it most likely does not \
                 trust {whose}: have the server's administrator trust it"
            )
        }
        "BadIdentityTokenInvalid" | "BadIdentityTokenRejected" | "BadUserAccessDenied" => {
            format!("the server refused the user identity ({name})")
        }
        _ => format!("{name}: {}", code.sub_code().description()),
    }
}

/// The staged trust list for a tedge-dot PKI, unless `--pki-dir` names
/// another directory. Unsecured sessions validate no certificate.
fn stage_pki(args: &ConnectionArgs, policy: SecurityPolicyArg) -> Result<Option<StagedPki>> {
    let Some(tedge) = &args.extras.tedge_dot_pki else {
        return Ok(None);
    };
    if policy == SecurityPolicyArg::None {
        return Ok(None);
    }
    if let Some(dir) = &args.pki_dir {
        let same = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if same(dir) != same(tedge) {
            debug!(pki = %dir.display(), "--pki-dir differs from tedge-dot's; using it as is");
            return Ok(None);
        }
    }
    let pki = StagedPki::stage(tedge)?;
    info!(
        pki = %tedge.display(),
        trusted = pki.trusted(),
        "using tedge-dot's trusted server certificates"
    );
    if args.extras.certificate.is_none() {
        warn!(
            pki = %tedge.display(),
            "no tedge-dot application certificate; the scan presents a temporary one the server does not know"
        );
    }
    Ok(Some(pki))
}

/// Build a configured [`Client`] from connection args, with the staged
/// tedge-dot trust list it uses (kept alive as long as the client).
fn build_client(
    args: &ConnectionArgs,
    policy: SecurityPolicyArg,
) -> Result<(Client, Option<StagedPki>)> {
    let extras = &args.extras;
    let mut builder = ClientBuilder::new()
        .application_name(extras.application_name.as_deref().unwrap_or(APP_NAME))
        .application_uri(extras.application_uri.as_deref().unwrap_or(APP_URI))
        .product_uri(PRODUCT_URI)
        .session_retry_limit(args.retry as i32)
        .session_retry_initial(Duration::from_millis(500))
        .create_sample_keypair(true)
        .trust_server_certs(args.trust_server);

    let pki = stage_pki(args, policy)?;
    if let Some(staged) = &pki {
        builder = builder.pki_dir(staged.path());
    } else if let Some(dir) = &args.pki_dir {
        builder = builder.pki_dir(dir.clone());
    }

    // A borrowed application certificate (e.g. the tedge-dot gateway's) is used
    // as is; never replace it with a generated one.
    if let Some((cert, key)) = &extras.certificate {
        debug!(certificate = %cert.display(), "using configured application certificate");
        builder = builder
            .certificate_path(cert.clone())
            .private_key_path(key.clone())
            .create_sample_keypair(false);
    }

    if !args.trust_server {
        debug!("server certificate trust is NOT automatic; untrusted certs land in pki/rejected");
    } else {
        warn!("--trust-server enabled: server certificates are trusted automatically (insecure)");
    }

    let client = builder
        .client()
        .map_err(|errs| ScanError::ClientBuild(errs.join("; ")))?;
    Ok((client, pki))
}

/// Resolve the identity token from the connection args, never logging secrets.
fn resolve_identity(args: &ConnectionArgs) -> Result<IdentityToken> {
    if let (Some(cert), Some(key)) = (&args.cert, &args.key) {
        return IdentityToken::new_x509_path(cert, key)
            .map_err(|e| ScanError::Credential(format!("failed to load x509 identity: {e}")));
    }

    if let Some(user) = &args.user {
        let password = resolve_password(args)?;
        return Ok(IdentityToken::new_user_name(user.clone(), password));
    }

    Ok(IdentityToken::Anonymous)
}

/// Resolve a password from `--password`, supporting `env:VAR` and secure prompt.
/// A literal password from a tedge-dot config is used when `--password` is absent.
fn resolve_password(args: &ConnectionArgs) -> Result<String> {
    if let (None, Some(literal)) = (&args.password, &args.extras.password) {
        return Ok(literal.0.clone());
    }
    match &args.password {
        Some(raw) => {
            if let Some(var) = raw.strip_prefix("env:") {
                std::env::var(var).map_err(|_| {
                    ScanError::Credential(format!("environment variable '{var}' is not set"))
                })
            } else {
                Ok(raw.clone())
            }
        }
        None => {
            // Prompt securely; the typed characters are never echoed or logged.
            rpassword::prompt_password("Password: ")
                .map_err(|e| ScanError::Credential(format!("failed to read password: {e}")))
        }
    }
}

/// Validate that an endpoint URL is an OPC UA TCP URL.
fn validate_endpoint(endpoint: &str) -> Result<()> {
    if endpoint.starts_with("opc.tcp://") {
        Ok(())
    } else {
        Err(ScanError::InvalidEndpoint(endpoint.to_string()))
    }
}

/// Refuse or warn about a password that would travel unprotected (tedge-dot
/// connector spec §6.2): on a channel without message security, or on a
/// signed-only channel whose UserName token policy explicitly names `None`.
async fn check_password_protection(
    client: &Client,
    endpoint: &str,
    policy: SecurityPolicy,
    mode: MessageSecurityMode,
    args: &ConnectionArgs,
) -> Result<()> {
    let unprotected = match mode {
        MessageSecurityMode::None => Some("the channel has no message security"),
        MessageSecurityMode::Sign => {
            let endpoints = client
                .get_server_endpoints_from_url(endpoint)
                .await
                .map_err(|e| ScanError::service("GetEndpoints", e.status()))?;
            let token_policy_none =
                Client::find_matching_endpoint(&endpoints, endpoint, policy, mode)
                    .and_then(|ep| ep.user_identity_tokens)
                    .unwrap_or_default()
                    .iter()
                    .find(|t| t.token_type == opcua::types::UserTokenType::UserName)
                    .is_some_and(|t| {
                        SecurityPolicy::from_uri(t.security_policy_uri.as_ref())
                            == SecurityPolicy::None
                    });
            token_policy_none.then_some(
                "the channel is only signed and the server's username token policy names None",
            )
        }
        _ => None,
    };
    let Some(why) = unprotected else {
        return Ok(());
    };
    if args.extras.refuse_plaintext_password {
        return Err(ScanError::Credential(format!(
            "plaintext password refused: {why}; set allow_plaintext_password = true to allow it"
        )));
    }
    warn!("the password is sent unprotected: {why}");
    Ok(())
}

fn security_policy(arg: SecurityPolicyArg) -> SecurityPolicy {
    match arg {
        SecurityPolicyArg::None => SecurityPolicy::None,
        SecurityPolicyArg::Basic128Rsa15 => SecurityPolicy::Basic128Rsa15,
        SecurityPolicyArg::Basic256 => SecurityPolicy::Basic256,
        SecurityPolicyArg::Basic256Sha256 => SecurityPolicy::Basic256Sha256,
        SecurityPolicyArg::Aes128Sha256RsaOaep => SecurityPolicy::Aes128Sha256RsaOaep,
        SecurityPolicyArg::Aes256Sha256RsaPss => SecurityPolicy::Aes256Sha256RsaPss,
    }
}

fn security_mode(arg: SecurityModeArg) -> MessageSecurityMode {
    match arg {
        SecurityModeArg::None => MessageSecurityMode::None,
        SecurityModeArg::Sign => MessageSecurityMode::Sign,
        SecurityModeArg::SignAndEncrypt => MessageSecurityMode::SignAndEncrypt,
    }
}

fn security_mode_name(mode: MessageSecurityMode) -> String {
    match mode {
        MessageSecurityMode::None => "None",
        MessageSecurityMode::Sign => "Sign",
        MessageSecurityMode::SignAndEncrypt => "SignAndEncrypt",
        _ => "Invalid",
    }
    .to_string()
}

fn user_token_type_name(t: opcua::types::UserTokenType) -> String {
    use opcua::types::UserTokenType::*;
    match t {
        Anonymous => "Anonymous",
        UserName => "UserName",
        Certificate => "Certificate",
        IssuedToken => "IssuedToken",
    }
    .to_string()
}

/// Shorten a security policy URI such as
/// `http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256` to `Basic256Sha256`.
pub fn shorten_policy_uri(uri: &str) -> String {
    uri.rsplit('#').next().unwrap_or(uri).to_string()
}
