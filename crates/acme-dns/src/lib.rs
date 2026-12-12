//! Pure-Rust ACME v2 (RFC 8555) DNS-01 client for Let's Encrypt + DuckDNS.
//! Issues real trusted TLS certificates with zero external `acme.sh` / OpenSSL dependencies.

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rand_core::OsRng;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

const LETS_ENCRYPT_PROD: &str = "https://acme-v02.api.letsencrypt.org/directory";
const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuckDnsConfig {
    /// Either `mycar` or `mycar.duckdns.org`.
    pub subdomain: String,
    /// DuckDNS account token (kept local on device, chmod 600).
    pub token: String,
    #[serde(default)]
    pub staging: bool,
}

impl DuckDnsConfig {
    /// Returns `(short_subdomain, full_fqdn)` normalized to lowercase.
    pub fn normalized(&self) -> Result<(String, String)> {
        let trimmed = self.subdomain.trim().to_ascii_lowercase();
        let short = trimmed
            .strip_suffix(".duckdns.org")
            .unwrap_or(&trimmed)
            .trim_matches('.');
        if short.is_empty()
            || !short
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("invalid DuckDNS subdomain: {:?}", self.subdomain);
        }
        Ok((short.to_string(), format!("{short}.duckdns.org")))
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CertStatus {
    SelfSigned,
    Issuing { domain: String, step: String },
    Issued { domain: String, issued_at_epoch: u64 },
    Failed { domain: String, reason: String },
}

#[derive(Debug, Deserialize)]
struct AcmeDirectory {
    #[serde(rename = "newNonce")]
    new_nonce: String,
    #[serde(rename = "newAccount")]
    new_account: String,
    #[serde(rename = "newOrder")]
    new_order: String,
}

struct AcmeAccount {
    key: SigningKey,
    jwk: Value,
    thumbprint: String,
    kid: Option<String>,
}

impl AcmeAccount {
    fn load_or_create(path: &Path) -> Result<Self> {
        let key = if let Ok(der) = std::fs::read(path) {
            SigningKey::from_pkcs8_der(&der).unwrap_or_else(|_| SigningKey::random(&mut OsRng))
        } else {
            let fresh = SigningKey::random(&mut OsRng);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(der) = fresh.to_pkcs8_der() {
                let _ = std::fs::write(path, der.as_bytes());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                }
            }
            fresh
        };

        let vk = VerifyingKey::from(&key);
        let point = vk.to_encoded_point(false);
        let x = URL_SAFE_NO_PAD.encode(point.x().context("missing x coord")?);
        let y = URL_SAFE_NO_PAD.encode(point.y().context("missing y coord")?);
        let jwk = json!({
            "crv": "P-256",
            "kty": "EC",
            "x": x,
            "y": y,
        });
        let thumbprint = jwk_thumbprint(&x, &y);

        Ok(Self {
            key,
            jwk,
            thumbprint,
            kid: None,
        })
    }

    fn sign_jws(&self, url: &str, nonce: &str, payload: Option<&Value>) -> Result<Value> {
        let protected_obj = if let Some(kid) = &self.kid {
            json!({
                "alg": "ES256",
                "kid": kid,
                "nonce": nonce,
                "url": url,
            })
        } else {
            json!({
                "alg": "ES256",
                "jwk": self.jwk,
                "nonce": nonce,
                "url": url,
            })
        };
        let protected_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&protected_obj)?);
        let payload_b64 = match payload {
            Some(v) => URL_SAFE_NO_PAD.encode(serde_json::to_vec(v)?),
            None => String::new(), // POST-as-GET empty payload
        };
        let signing_input = format!("{protected_b64}.{payload_b64}");
        let sig: Signature = self.key.sign(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        Ok(json!({
            "protected": protected_b64,
            "payload": payload_b64,
            "signature": sig_b64,
        }))
    }
}

/// RFC 7638 canonical JWK thumbprint for EC P-256 (keys strictly sorted: crv, kty, x, y).
pub fn jwk_thumbprint(x_b64: &str, y_b64: &str) -> String {
    let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x_b64}","y":"{y_b64}"}}"#);
    let digest = Sha256::digest(canonical.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// RFC 8555 DNS-01 TXT record value: `base64url(SHA-256("{token}.{thumbprint}"))`.
pub fn dns01_txt_value(token: &str, thumbprint: &str) -> String {
    let key_auth = format!("{token}.{thumbprint}");
    let digest = Sha256::digest(key_auth.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

async fn fetch_nonce(http: &reqwest::Client, url: &str) -> Result<String> {
    let resp = http.head(url).send().await?.error_for_status()?;
    resp.headers()
        .get("replay-nonce")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .context("ACME server did not return Replay-Nonce")
}

async fn acme_post(
    http: &reqwest::Client,
    account: &AcmeAccount,
    nonce: &mut String,
    url: &str,
    payload: Option<&Value>,
) -> Result<(reqwest::header::HeaderMap, String)> {
    let body = account.sign_jws(url, nonce, payload)?;
    let resp = http
        .post(url)
        .header("Content-Type", "application/jose+json")
        .json(&body)
        .send()
        .await?;

    if let Some(next_nonce) = resp
        .headers()
        .get("replay-nonce")
        .and_then(|v| v.to_str().ok())
    {
        *nonce = next_nonce.to_string();
    }
    let status = resp.status();
    let headers = resp.headers().clone();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("ACME POST {url} failed ({status}): {text}");
    }
    Ok((headers, text))
}

async fn update_duckdns_txt(
    http: &reqwest::Client,
    subdomain: &str,
    token: &str,
    txt: &str,
    clear: bool,
) -> Result<()> {
    let url = if clear {
        format!("https://www.duckdns.org/update?domains={subdomain}&token={token}&txt=&clear=true")
    } else {
        format!("https://www.duckdns.org/update?domains={subdomain}&token={token}&txt={txt}")
    };
    let resp = http.get(&url).send().await?.error_for_status()?;
    let body = resp.text().await?;
    if body.trim() != "OK" {
        bail!("DuckDNS TXT update rejected (body={body:?}); check subdomain and token");
    }
    Ok(())
}

/// Issues a real Let's Encrypt certificate via DuckDNS DNS-01 and saves it to `state_dir/certs/`.
/// Returns `(cert_pem, key_pem)` ready for immediate TLS hot-reload.
pub async fn issue_duckdns_cert<F>(
    cfg: &DuckDnsConfig,
    state_dir: &Path,
    mut on_step: F,
) -> Result<(Vec<u8>, Vec<u8>)>
where
    F: FnMut(&str),
{
    let (subdomain, fqdn) = cfg.normalized()?;
    if cfg.token.trim().is_empty() {
        bail!("DuckDNS token cannot be empty");
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("dashplay-rust/0.2.0")
        .build()?;

    let dir_url = if cfg.staging {
        LETS_ENCRYPT_STAGING
    } else {
        LETS_ENCRYPT_PROD
    };

    on_step("连接 Let's Encrypt 目录...");
    info!(%fqdn, staging = cfg.staging, "starting ACME DNS-01 certificate issuance");
    let directory: AcmeDirectory = http.get(dir_url).send().await?.error_for_status()?.json().await?;
    let mut nonce = fetch_nonce(&http, &directory.new_nonce).await?;

    let mut account = AcmeAccount::load_or_create(&state_dir.join("acme_account.pk8"))?;

    on_step("注册/加载 ACME 账户...");
    let (acc_headers, _) = acme_post(
        &http,
        &account,
        &mut nonce,
        &directory.new_account,
        Some(&json!({ "termsOfServiceAgreed": true })),
    )
    .await?;
    let kid = acc_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .context("ACME newAccount missing Location header")?
        .to_string();
    account.kid = Some(kid);

    on_step("创建域名证书订单...");
    let (order_headers, order_text) = acme_post(
        &http,
        &account,
        &mut nonce,
        &directory.new_order,
        Some(&json!({
            "identifiers": [{ "type": "dns", "value": fqdn }]
        })),
    )
    .await?;
    let order_url = order_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .context("ACME newOrder missing Location header")?
        .to_string();
    let order_json: Value = serde_json::from_str(&order_text)?;
    let finalize_url = order_json["finalize"]
        .as_str()
        .context("missing finalize URL")?
        .to_string();

    if order_json["status"].as_str() != Some("ready") {
        let authz_url = order_json["authorizations"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .context("missing authorization URL")?
            .to_string();

        let (_, authz_text) = acme_post(&http, &account, &mut nonce, &authz_url, None).await?;
        let authz_json: Value = serde_json::from_str(&authz_text)?;
        if authz_json["status"].as_str() != Some("valid") {
            let challenge = authz_json["challenges"]
                .as_array()
                .and_then(|arr| arr.iter().find(|c| c["type"].as_str() == Some("dns-01")))
                .context("no dns-01 challenge offered")?;
            let chal_url = challenge["url"]
                .as_str()
                .context("missing challenge url")?
                .to_string();
            let chal_token = challenge["token"]
                .as_str()
                .context("missing challenge token")?;
            let txt_val = dns01_txt_value(chal_token, &account.thumbprint);

            on_step("写入 DuckDNS TXT 验证记录...");
            update_duckdns_txt(&http, &subdomain, cfg.token.trim(), &txt_val, false).await?;
            info!(%subdomain, "DuckDNS TXT record updated; waiting 12s for propagation");

            on_step("等待 DuckDNS DNS 生效 (12s)...");
            tokio::time::sleep(Duration::from_secs(12)).await;

            on_step("触发 Let's Encrypt DNS-01 校验...");
            let _ = acme_post(&http, &account, &mut nonce, &chal_url, Some(&json!({}))).await?;

            // Poll order until ready
            let mut ready = false;
            for attempt in 1..=30 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                let (_, poll_text) = acme_post(&http, &account, &mut nonce, &order_url, None).await?;
                let poll_json: Value = serde_json::from_str(&poll_text)?;
                let st = poll_json["status"].as_str().unwrap_or("unknown");
                debug!(attempt, status = st, "polling ACME order");
                match st {
                    "ready" | "valid" => {
                        ready = true;
                        break;
                    }
                    "invalid" => {
                        let _ = update_duckdns_txt(&http, &subdomain, cfg.token.trim(), "", true).await;
                        bail!("ACME DNS-01 validation failed: {poll_text}");
                    }
                    _ => {}
                }
            }
            let _ = update_duckdns_txt(&http, &subdomain, cfg.token.trim(), "", true).await;
            if !ready {
                bail!("ACME DNS-01 validation timed out after 90s");
            }
        }
    }

    on_step("生成密钥与 CSR 并签发正式证书...");
    let domain_key = KeyPair::generate()?;
    let mut csr_params = CertificateParams::new(vec![fqdn.clone()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, fqdn.clone());
    csr_params.distinguished_name = dn;
    let csr = csr_params.serialize_request(&domain_key)?;
    let csr_b64 = URL_SAFE_NO_PAD.encode(csr.der());

    let (_, fin_text) = acme_post(
        &http,
        &account,
        &mut nonce,
        &finalize_url,
        Some(&json!({ "csr": csr_b64 })),
    )
    .await?;
    let mut fin_json: Value = serde_json::from_str(&fin_text)?;

    for _ in 0..20 {
        if fin_json["status"].as_str() == Some("valid") && fin_json["certificate"].is_string() {
            break;
        }
        if fin_json["status"].as_str() == Some("invalid") {
            bail!("ACME finalize failed: {fin_json}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (_, t) = acme_post(&http, &account, &mut nonce, &order_url, None).await?;
        fin_json = serde_json::from_str(&t)?;
    }

    let cert_url = fin_json["certificate"]
        .as_str()
        .context("ACME order valid but certificate URL missing")?;

    on_step("下载正式证书链并热加载...");
    let (_, cert_pem_str) = acme_post(&http, &account, &mut nonce, cert_url, None).await?;
    let cert_pem = cert_pem_str.into_bytes();
    let key_pem = domain_key.serialize_pem().into_bytes();

    let cert_dir = state_dir.join("certs");
    std::fs::create_dir_all(&cert_dir)?;
    std::fs::write(cert_dir.join("server.crt"), &cert_pem)?;
    std::fs::write(cert_dir.join("server.key"), &key_pem)?;

    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let meta = CertStatus::Issued {
        domain: fqdn.clone(),
        issued_at_epoch: now_epoch,
    };
    if let Ok(m) = serde_json::to_string_pretty(&meta) {
        let _ = std::fs::write(cert_dir.join("cert_status.json"), m);
    }

    info!(%fqdn, "Let's Encrypt TLS certificate issued and saved");
    Ok((cert_pem, key_pem))
}

/// Configures OpenWrt `dnsmasq` to resolve `fqdn` locally to `vip` (e.g. `100.96.0.2`) so Tesla browser
/// loads the trusted domain locally without traversing the internet, and persists across reboots via UCI.
pub fn configure_openwrt_dns_mapping(fqdn: &str, vip: &str) {
    let content = format!(
        "rebind-domain-ok=/{fqdn}/\nrebind-domain-ok=/dashplay.lan/\naddress=/{fqdn}/{vip}\naddress=/dashplay.lan/{vip}\n"
    );

    let mut wrote_any = false;
    if let Ok(entries) = std::fs::read_dir("/tmp") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("dnsmasq.") && s.ends_with(".d") && entry.path().is_dir() {
                if std::fs::write(entry.path().join("dashplay-rust.conf"), &content).is_ok() {
                    wrote_any = true;
                }
            }
        }
    }

    // Also persist via OpenWrt UCI so reboot preserves local resolution & rebind whitelist
    let uci_script = format!(
        "uci -q del_list dhcp.@dnsmasq[0].rebind_domain='{fqdn}'; \
         uci add_list dhcp.@dnsmasq[0].rebind_domain='{fqdn}'; \
         uci -q del_list dhcp.@dnsmasq[0].rebind_domain='dashplay.lan'; \
         uci add_list dhcp.@dnsmasq[0].rebind_domain='dashplay.lan'; \
         uci -q del_list dhcp.@dnsmasq[0].address='/{fqdn}/{vip}'; \
         uci add_list dhcp.@dnsmasq[0].address='/{fqdn}/{vip}'; \
         uci -q del_list dhcp.@dnsmasq[0].address='/dashplay.lan/{vip}'; \
         uci add_list dhcp.@dnsmasq[0].address='/dashplay.lan/{vip}'; \
         uci commit dhcp && /etc/init.d/dnsmasq restart"
    );
    let uci_ok = std::process::Command::new("/bin/sh")
        .args(["-c", &uci_script])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if wrote_any || uci_ok {
        info!(%fqdn, %vip, "configured OpenWrt dnsmasq local mapping");
    } else {
        warn!(%fqdn, "skipped dnsmasq mapping (not running on OpenWrt)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_duckdns_subdomains() {
        let c1 = DuckDnsConfig {
            subdomain: "MyCar".into(),
            token: "tok".into(),
            staging: false,
        };
        assert_eq!(
            c1.normalized().unwrap(),
            ("mycar".into(), "mycar.duckdns.org".into())
        );

        let c2 = DuckDnsConfig {
            subdomain: "tesla-f50.duckdns.org".into(),
            token: "tok".into(),
            staging: false,
        };
        assert_eq!(
            c2.normalized().unwrap(),
            ("tesla-f50".into(), "tesla-f50.duckdns.org".into())
        );
    }

    #[test]
    fn computes_deterministic_rfc8555_dns01_txt() {
        let tp = jwk_thumbprint("abc", "def");
        let txt = dns01_txt_value("token123", &tp);
        assert_eq!(txt.len(), 43); // base64url(32-byte SHA-256) without padding
    }
}
