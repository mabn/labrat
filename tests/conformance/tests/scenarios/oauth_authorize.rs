//! The OAuth authorization endpoint as a browser meets it (`/oauth/authorize`): signing in
//! first, the consent page, every way a request can be wrong, approving and denying, PKCE
//! and OpenID parameters, and when GitLab skips the consent page.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{AppSpec, Owner, PASSWORD, location, query_param};

#[tokio::test]
async fn oauth_authorize() {
    let mut s = Scenario::new("oauth_authorize").await;
    s.oauth_clear_instance_applications().await;
    let (_, ana, _) = s.oauth_user("ana", false).await;
    let (_, adm, _) = s.oauth_user("adm", true).await;
    let cb = "http://cb.example/cb";
    let conf = s.oauth_app("confidential app", "Conf", cb, "api read_user openid profile email", true).await;
    let public = s.oauth_app("public app", "Pub", "http://cb.example/one\nhttp://cb.example/two", "read_user read_api", false).await;
    let native = s.oauth_app("native app", "Native", "com.example.app:/cb", "read_user", false).await;
    s.settle().await;
    let ana_s = s.web_sign_in(&ana, PASSWORD).await;
    let adm_s = s.web_sign_in(&adm, PASSWORD).await;
    let trusted_name = s.name("Trusted");
    let trusted = s
        .web_application(&adm_s, Owner::Admin, AppSpec { name: &trusted_name, redirect_uri: cb, scopes: &["read_user", "api"], confidential: true, device_code: false, trusted: true })
        .await;

    let base = |client: &str| vec![("client_id", client.to_string()), ("redirect_uri", cb.to_string()), ("response_type", "code".to_string()), ("state", "st-1".to_string()), ("scope", "read_user".to_string())];
    let with = |mut v: Vec<(&'static str, String)>, k: &'static str, val: Option<&str>| {
        v.retain(|(n, _)| *n != k);
        if let Some(x) = val {
            v.push((k, x.to_string()));
        }
        v
    };
    let auth = async |s: &mut Scenario, label: &str, session: Option<&str>, p: Vec<(&'static str, String)>| {
        let pairs: Vec<(&str, &str)> = p.iter().map(|(k, v)| (*k, v.as_str())).collect();
        s.oauth_authorize(label, session, &pairs).await
    };

    // Not signed in: to the sign-in page.
    auth(&mut s, "anonymous", None, base(&conf.uid)).await;
    // The consent page and what it carries.
    let page = auth(&mut s, "consent", Some(&ana_s), base(&conf.uid)).await;
    auth(&mut s, "consent for an admin", Some(&adm_s), base(&conf.uid)).await;
    auth(&mut s, "no scope: the app's", Some(&ana_s), with(base(&conf.uid), "scope", None)).await;
    auth(&mut s, "blank scope", Some(&ana_s), with(base(&conf.uid), "scope", Some(""))).await;
    auth(&mut s, "several scopes", Some(&ana_s), with(base(&conf.uid), "scope", Some("openid profile email read_user"))).await;
    auth(&mut s, "plus-separated scopes", Some(&ana_s), with(base(&conf.uid), "scope", Some("openid+email"))).await;
    auth(&mut s, "scope the app lacks", Some(&ana_s), with(base(&conf.uid), "scope", Some("sudo"))).await;
    auth(&mut s, "unknown scope", Some(&ana_s), with(base(&conf.uid), "scope", Some("read_user nonsense"))).await;
    auth(&mut s, "no state", Some(&ana_s), with(base(&conf.uid), "state", None)).await;
    auth(&mut s, "odd state", Some(&ana_s), with(base(&conf.uid), "state", Some("a b&c=d/é<>\""))).await;
    auth(&mut s, "nonce", Some(&ana_s), with(with(base(&conf.uid), "scope", Some("openid")), "nonce", Some("n-123"))).await;
    auth(&mut s, "pkce S256", Some(&ana_s), with(with(base(&conf.uid), "code_challenge", Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")), "code_challenge_method", Some("S256"))).await;
    auth(&mut s, "pkce plain", Some(&ana_s), with(with(base(&conf.uid), "code_challenge", Some("plain-verifier-0123456789-0123456789-0123")), "code_challenge_method", Some("plain"))).await;
    auth(&mut s, "pkce default method", Some(&ana_s), with(base(&conf.uid), "code_challenge", Some("plain-verifier-0123456789-0123456789-0123"))).await;
    auth(&mut s, "pkce bad method", Some(&ana_s), with(with(base(&conf.uid), "code_challenge", Some("abc")), "code_challenge_method", Some("S512"))).await;
    auth(&mut s, "pkce method only", Some(&ana_s), with(base(&conf.uid), "code_challenge_method", Some("S256"))).await;
    // Wrong requests.
    auth(&mut s, "unknown client", Some(&ana_s), base("0000000000000000000000000000000000000000000000000000000000000000")).await;
    auth(&mut s, "no client", Some(&ana_s), with(base(&conf.uid), "client_id", None)).await;
    auth(&mut s, "other redirect uri", Some(&ana_s), with(base(&conf.uid), "redirect_uri", Some("http://evil.example/cb"))).await;
    auth(&mut s, "redirect uri with extra path", Some(&ana_s), with(base(&conf.uid), "redirect_uri", Some("http://cb.example/cb/more"))).await;
    auth(&mut s, "redirect uri with query", Some(&ana_s), with(base(&conf.uid), "redirect_uri", Some("http://cb.example/cb?x=1"))).await;
    auth(&mut s, "no redirect uri, one registered", Some(&ana_s), with(base(&conf.uid), "redirect_uri", None)).await;
    auth(&mut s, "no redirect uri, two registered", Some(&ana_s), with(base(&public.uid), "redirect_uri", None)).await;
    auth(&mut s, "second registered uri", Some(&ana_s), with(base(&public.uid), "redirect_uri", Some("http://cb.example/two"))).await;
    auth(&mut s, "custom scheme uri", Some(&ana_s), with(base(&native.uid), "redirect_uri", Some("com.example.app:/cb"))).await;
    auth(&mut s, "no response type", Some(&ana_s), with(base(&conf.uid), "response_type", None)).await;
    auth(&mut s, "implicit response type", Some(&ana_s), with(base(&conf.uid), "response_type", Some("token"))).await;
    auth(&mut s, "unknown response type", Some(&ana_s), with(base(&conf.uid), "response_type", Some("id_token"))).await;
    auth(&mut s, "hybrid response type", Some(&ana_s), with(base(&conf.uid), "response_type", Some("code id_token"))).await;
    auth(&mut s, "response mode fragment", Some(&ana_s), with(base(&conf.uid), "response_mode", Some("fragment"))).await;
    auth(&mut s, "prompt none", Some(&ana_s), with(base(&conf.uid), "prompt", Some("none"))).await;
    auth(&mut s, "prompt login", Some(&ana_s), with(base(&conf.uid), "prompt", Some("login"))).await;
    auth(&mut s, "sign-in scope downgrade", Some(&ana_s), with(with(base(&conf.uid), "scope", Some("api")), "gl_auth_type", Some("login"))).await;

    // Deny, then approve.
    s.oauth_decide("deny", &ana_s, &page, false).await;
    let ok = s.oauth_decide("approve", &ana_s, &page, true).await;
    let code = query_param(&location(&ok), "code").unwrap_or_default();
    s.oauth_token("exchange", &[("grant_type", "authorization_code"), ("code", &code), ("client_id", &conf.uid), ("client_secret", &conf.secret), ("redirect_uri", cb)]).await;
    // A token for these scopes exists: a confidential app skips the consent page.
    auth(&mut s, "again, same scopes", Some(&ana_s), base(&conf.uid)).await;
    auth(&mut s, "again, fewer scopes", Some(&ana_s), with(base(&conf.uid), "scope", Some("openid"))).await;
    auth(&mut s, "again, more scopes", Some(&ana_s), with(base(&conf.uid), "scope", Some("read_user api"))).await;
    auth(&mut s, "again, no scope", Some(&ana_s), with(base(&conf.uid), "scope", None)).await;
    auth(&mut s, "again, other state", Some(&ana_s), with(base(&conf.uid), "state", Some("st-2"))).await;
    // A public app always asks.
    let p2 = auth(&mut s, "public consent", Some(&ana_s), with(base(&public.uid), "redirect_uri", Some("http://cb.example/one"))).await;
    s.oauth_decide("public approve", &ana_s, &p2, true).await;
    auth(&mut s, "public again", Some(&ana_s), with(base(&public.uid), "redirect_uri", Some("http://cb.example/one"))).await;
    // Posted fields that differ from the page's.
    let mut tampered = page.clone();
    tampered.body["fields"]["scope"] = "api".into();
    s.oauth_decide("approve more than shown", &ana_s, &tampered, true).await;
    let mut tampered = page.clone();
    tampered.body["fields"]["redirect_uri"] = "http://evil.example/cb".into();
    s.oauth_decide("approve to another uri", &ana_s, &tampered, true).await;
    let mut tampered = page.clone();
    tampered.body["fields"]["client_id"] = "0000".into();
    s.oauth_decide("approve unknown client", &ana_s, &tampered, true).await;
    s.oauth_decide("deny unknown client", &ana_s, &tampered, false).await;
    // A trusted app never asks.
    auth(&mut s, "trusted", Some(&ana_s), base(&trusted.uid)).await;
    auth(&mut s, "trusted anonymous", None, base(&trusted.uid)).await;
    s.oauth_clear_instance_applications().await;
    s.finish();
}
