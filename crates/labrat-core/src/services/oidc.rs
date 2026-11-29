//! OpenID Connect pieces of the OAuth provider (`doorkeeper-openid_connect` as
//! `config/initializers/doorkeeper_openid_connect.rb` sets it up): signing keys, ID tokens and
//! the claims GitLab adds.
//!
//! The instance's keys are made on first use and kept in `instance_secrets`. Like GitLab's
//! discovery document, the key set has two keys: the OpenID Connect signing key (which signs ID
//! tokens) and the CI job token key.

use crate::model::User;
use crate::{Result, time};
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::KeyPair as _;
use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

fn secret(c: &Connection, name: &str, make: impl FnOnce() -> String) -> Result<String> {
    if let Some(v) = c.query_row("SELECT value FROM instance_secrets WHERE name = ?1", [name], |r| r.get::<_, String>(0)).optional()? {
        return Ok(v);
    }
    let v = make();
    c.execute("INSERT INTO instance_secrets (name, value) VALUES (?1, ?2)", params![name, v])?;
    Ok(v)
}

pub struct SigningKey {
    pair: KeyPair,
    pub kid: String,
    pub n: String,
    pub e: String,
}

/// A DER `RSAPublicKey` (`SEQUENCE { INTEGER n, INTEGER e }`) as its two integers.
fn rsa_public_parts(der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    fn read(d: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let tag = *d.first()?;
        let mut len = *d.get(1)? as usize;
        let mut at = 2;
        if len & 0x80 != 0 {
            let n = len & 0x7f;
            len = 0;
            for i in 0..n {
                len = (len << 8) | *d.get(2 + i)? as usize;
            }
            at += n;
        }
        Some((tag, d.get(at..at + len)?, d.get(at + len..)?))
    }
    let (_, seq, _) = read(der)?;
    let (_, n, rest) = read(seq)?;
    let (_, e, _) = read(rest)?;
    let strip = |v: &[u8]| v.iter().skip_while(|b| **b == 0).copied().collect::<Vec<u8>>();
    Some((strip(n), strip(e)))
}

fn load(der_hex: &str) -> SigningKey {
    let pair = KeyPair::from_pkcs8(&hex::decode(der_hex).expect("key hex")).expect("signing key");
    let (n, e) = rsa_public_parts(pair.public_key().as_ref()).expect("RSA public key");
    let (n, e) = (b64(&n), b64(&e));
    // RFC 7638 thumbprint, as `JWT::JWK` names keys.
    let kid = b64(&Sha256::digest(format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#).as_bytes()));
    SigningKey { pair, kid, n, e }
}

fn generate() -> String {
    use aws_lc_rs::encoding::AsDer;
    let pair = KeyPair::generate(KeySize::Rsa2048).expect("RSA key generation");
    hex::encode(pair.as_der().expect("PKCS#8").as_ref())
}

/// The instance's signing keys: the OpenID Connect key first.
pub fn keys(c: &Connection) -> Result<Vec<SigningKey>> {
    let a = secret(c, "openid_connect_signing_key", generate)?;
    let b = secret(c, "ci_jwt_signing_key", generate)?;
    Ok(vec![load(&a), load(&b)])
}

/// `GET /oauth/discovery/keys`. EE's key set has a third key (as its discovery shows).
pub fn jwks(c: &Connection, ee: bool) -> Result<Value> {
    let mut keys = keys(c)?;
    if ee {
        keys.push(load(&secret(c, "ee_signing_key", generate)?));
    }
    let keys: Vec<Value> = keys
        .iter()
        .map(|k| json!({"kty": "RSA", "kid": k.kid, "e": k.e, "n": k.n, "use": "sig", "alg": "RS256"}))
        .collect();
    Ok(json!({"keys": keys}))
}

/// A JWT signed with the OpenID Connect key (RS256).
pub fn sign(c: &Connection, claims: &Value) -> Result<String> {
    let key = keys(c)?.remove(0);
    let header = json!({"typ": "JWT", "kid": key.kid, "alg": "RS256"});
    let input = format!("{}.{}", b64(header.to_string().as_bytes()), b64(claims.to_string().as_bytes()));
    let mut sig = vec![0u8; key.pair.public_modulus_len()];
    key.pair
        .sign(&aws_lc_rs::signature::RSA_PKCS1_SHA256, &aws_lc_rs::rand::SystemRandom::new(), input.as_bytes(), &mut sig)
        .map_err(|_| anyhow::anyhow!("signing failed"))?;
    Ok(format!("{input}.{}", b64(&sig)))
}

/// `sub_legacy`: a stable hash of the user id and an instance secret.
pub fn sub_legacy(c: &Connection, user_id: i64) -> Result<String> {
    let base = secret(c, "secret_key_base", || hex::encode(rand::random::<[u8; 32]>()))?;
    Ok(hex::encode(Sha256::digest(format!("{user_id}-{base}").as_bytes())))
}

/// Group full paths for the `groups*` claims: every group the user belongs to (with the
/// subgroups of those), the direct memberships, and the direct ones at an access level.
fn groups(c: &Connection, user: &User) -> Result<(Vec<String>, Vec<String>, [Vec<String>; 3])> {
    let mut st = c.prepare(
        "SELECT n.id, r.path, m.access_level FROM members m JOIN namespaces n ON n.id = m.source_id
         JOIN routes r ON r.source_type = 'Namespace' AND r.source_id = n.id
         WHERE m.user_id = ?1 AND m.source_type = 'Namespace' AND n.type = 'Group' ORDER BY n.id",
    )?;
    let direct: Vec<(i64, String, i64)> = st.query_map([user.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    // `membership_groups`: the direct memberships, then their subgroups.
    let mut all: Vec<(i64, String)> = direct.iter().map(|(id, p, _)| (*id, p.clone())).collect();
    for (_, path, _) in &direct {
        let mut st = c.prepare(
            "SELECT n.id, r.path FROM namespaces n JOIN routes r ON r.source_type = 'Namespace' AND r.source_id = n.id
             WHERE n.type = 'Group' AND (r.path = ?1 OR r.path LIKE ?2) ORDER BY n.id",
        )?;
        for row in st.query_map(params![path, format!("{path}/%")], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let row = row?;
            if !all.iter().any(|(id, _)| *id == row.0) {
                all.push(row);
            }
        }
    }
    let at = |level: i64| direct.iter().filter(|(_, _, l)| *l == level).map(|(_, p, _)| p.clone()).collect::<Vec<_>>();
    Ok((all.into_iter().map(|(_, p)| p).collect(), direct.iter().map(|(_, p, _)| p.clone()).collect(), [at(50), at(40), at(30)]))
}

/// Where the claims go.
#[derive(PartialEq, Clone, Copy)]
pub enum Response {
    IdToken,
    UserInfo,
}

/// The `openid` scope's claims for `user`, without the empty ones.
pub fn claims(c: &Connection, base_url: &str, user: &User, scopes: &[String], response: Response) -> Result<Map<String, Value>> {
    let email_scope = scopes.iter().any(|s| s == "email");
    let mut m = Map::new();
    m.insert("sub_legacy".into(), json!(sub_legacy(c, user.id)?));
    m.insert("name".into(), json!(user.name));
    m.insert("nickname".into(), json!(user.username));
    m.insert("preferred_username".into(), json!(user.username));
    let public_email = user.public_email.clone().filter(|e| !e.is_empty());
    let email = if email_scope { Some(user.email.clone()) } else { public_email.clone() };
    if let Some(e) = email {
        m.insert("email".into(), json!(e));
    }
    if email_scope {
        m.insert("email_verified".into(), json!(user.confirmed_at.is_some()));
    } else if public_email.is_some() {
        m.insert("email_verified".into(), json!(true));
    }
    if !user.website_url.is_empty() {
        let w = &user.website_url;
        let full = if w.starts_with("http://") || w.starts_with("https://") { w.clone() } else { format!("http://{w}") };
        m.insert("website".into(), json!(full));
    }
    m.insert("profile".into(), json!(format!("{base_url}/{}", user.username)));
    m.insert("picture".into(), json!(user.avatar_url()));
    let (all, direct, [owner, maintainer, developer]) = groups(c, user)?;
    match response {
        Response::UserInfo => {
            m.insert("groups".into(), json!(all));
            for (k, v) in [("owner", owner), ("maintainer", maintainer), ("developer", developer)] {
                if !v.is_empty() {
                    m.insert(format!("https://gitlab.org/claims/groups/{k}"), json!(v));
                }
            }
        }
        Response::IdToken => {
            m.insert("groups_direct".into(), json!(direct));
        }
    }
    Ok(m)
}

/// The ID token for an access token issued to `client_id` for `user`.
pub fn id_token(c: &Connection, base_url: &str, client_id: &str, user: &User, scopes: &[String], nonce: Option<&str>) -> Result<String> {
    let now = time::now() / 1000;
    let mut claims = Map::new();
    claims.insert("iss".into(), json!(base_url));
    claims.insert("sub".into(), json!(user.id.to_string()));
    claims.insert("aud".into(), json!(client_id));
    claims.insert("exp".into(), json!(now + super::oauth::ID_TOKEN_TTL_S));
    claims.insert("iat".into(), json!(now));
    if let Some(n) = nonce.filter(|n| !n.is_empty()) {
        claims.insert("nonce".into(), json!(n));
    }
    if let Some(t) = user.current_sign_in_at {
        claims.insert("auth_time".into(), json!(t / 1000));
    }
    claims.extend(self::claims(c, base_url, user, scopes, Response::IdToken)?);
    sign(c, &Value::Object(claims))
}
