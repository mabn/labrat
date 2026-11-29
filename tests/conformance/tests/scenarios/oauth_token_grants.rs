//! The OAuth token endpoint (`/oauth/token`) and its neighbours: every grant GitLab enables
//! (authorization code with and without PKCE, refresh token, password, client credentials),
//! client authentication, revocation (`/oauth/revoke`), token info and introspection.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{PASSWORD, Web};
use reqwest::Method;
use serde_json::json;

const POST: Method = Method::POST;

fn tok(r: &labrat_conformance::Res, k: &str) -> String {
    r.get(k).as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn oauth_token_grants() {
    let mut s = Scenario::new("oauth_token_grants").await;
    let admin = s.admin();
    s.oauth_clear_instance_applications().await;
    let (_, ana, _) = s.oauth_user("ana", false).await;
    let (blk_id, blk, _) = s.oauth_user("blk", false).await;
    let cb = "http://cb.example/cb";
    let conf = s.oauth_app("confidential app", "Conf", cb, "api read_user openid", true).await;
    let public = s.oauth_app("public app", "Pub", cb, "read_user api", false).await;
    s.settle().await;
    let ana_s = s.web_sign_in(&ana, PASSWORD).await;
    let p = |client: &str, scope: &str| vec![("client_id", client.to_string()), ("redirect_uri", cb.to_string()), ("response_type", "code".to_string()), ("state", "s".to_string()), ("scope", scope.to_string())];
    let code = async |s: &mut Scenario, label: &str, params: Vec<(&str, String)>| {
        let pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        s.oauth_code(label, &ana_s, &pairs).await
    };
    let ac = |c: &str| vec![("grant_type", "authorization_code".to_string()), ("code", c.to_string()), ("redirect_uri", cb.to_string())];
    let token = async |s: &mut Scenario, label: &str, form: Vec<(&str, String)>| {
        let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        s.oauth_token(label, &pairs).await
    };
    let with_client = |mut f: Vec<(&'static str, String)>, id: &str, secret: Option<&str>| {
        f.push(("client_id", id.to_string()));
        if let Some(x) = secret {
            f.push(("client_secret", x.to_string()));
        }
        f
    };

    // Authorization code.
    let c1 = code(&mut s, "code 1", p(&conf.uid, "read_user")).await;
    token(&mut s, "code: missing code", with_client(vec![("grant_type", "authorization_code".into()), ("redirect_uri", cb.into())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "code: wrong code", with_client(ac("nope"), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "code: wrong redirect uri", with_client(vec![("grant_type", "authorization_code".into()), ("code", c1.clone()), ("redirect_uri", "http://cb.example/other".into())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "code: no redirect uri", with_client(vec![("grant_type", "authorization_code".into()), ("code", c1.clone())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "code: no client", ac(&c1)).await;
    token(&mut s, "code: no secret", with_client(ac(&c1), &conf.uid, None)).await;
    token(&mut s, "code: wrong secret", with_client(ac(&c1), &conf.uid, Some("gloas-nope"))).await;
    token(&mut s, "code: other client", with_client(ac(&c1), &public.uid, None)).await;
    let t1 = s.step_web_req("code: basic auth", Web::post("/oauth/token").form(&ac(&c1).iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>()).basic(&conf.uid, &conf.secret).cache_headers()).await;
    let at1 = tok(&t1, "access_token");
    token(&mut s, "code: reused", with_client(ac(&c1), &conf.uid, Some(&conf.secret))).await;
    s.step_web_req("info after code reuse", Web::get("/oauth/token/info").bearer(&at1)).await;
    let c2 = code(&mut s, "code 2", p(&conf.uid, "read_user openid")).await;
    s.step_web_req("code: basic and post auth", Web::post("/oauth/token").form(&with_client(ac(&c2), &conf.uid, Some(&conf.secret)).iter().map(|(k, v)| (*k, v.as_str())).collect::<Vec<_>>()).basic(&conf.uid, &conf.secret).cache_headers()).await;
    let c3 = code(&mut s, "code 3", p(&conf.uid, "api")).await;
    s.step_web_req("code: json body", Web::post("/oauth/token").json(json!({"grant_type": "authorization_code", "code": c3, "redirect_uri": cb, "client_id": conf.uid, "client_secret": conf.secret})).cache_headers()).await;
    let c4 = code(&mut s, "public code", p(&public.uid, "read_user")).await;
    let pt = token(&mut s, "public: no secret", with_client(ac(&c4), &public.uid, None)).await;
    let c5 = code(&mut s, "public code 2", p(&public.uid, "read_user")).await;
    token(&mut s, "public: wrong secret", with_client(ac(&c5), &public.uid, Some("gloas-nope"))).await;
    token(&mut s, "public: no client id", ac(&c5)).await;

    // PKCE.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let pk = |m: &str, ch: &str| {
        let mut v = p(&public.uid, "read_user");
        v.push(("code_challenge", ch.to_string()));
        v.push(("code_challenge_method", m.to_string()));
        v
    };
    let k1 = code(&mut s, "pkce code", pk("S256", challenge)).await;
    token(&mut s, "pkce: no verifier", with_client(ac(&k1), &public.uid, None)).await;
    let mut f = with_client(ac(&k1), &public.uid, None);
    f.push(("code_verifier", "wrong-verifier-wrong-verifier-wrong-verifier".into()));
    token(&mut s, "pkce: wrong verifier", f).await;
    let mut f = with_client(ac(&k1), &public.uid, None);
    f.push(("code_verifier", verifier.into()));
    token(&mut s, "pkce: right verifier after a wrong one", f.clone()).await;
    let k2 = code(&mut s, "pkce code 2", pk("S256", challenge)).await;
    let mut f = with_client(ac(&k2), &public.uid, None);
    f.push(("code_verifier", verifier.into()));
    token(&mut s, "pkce: S256", f).await;
    let k3 = code(&mut s, "pkce plain code", pk("plain", verifier)).await;
    let mut f = with_client(ac(&k3), &public.uid, None);
    f.push(("code_verifier", verifier.into()));
    token(&mut s, "pkce: plain", f).await;
    let k4 = code(&mut s, "code without challenge", p(&conf.uid, "read_user")).await;
    let mut f = with_client(ac(&k4), &conf.uid, Some(&conf.secret));
    f.push(("code_verifier", verifier.into()));
    token(&mut s, "pkce: verifier without challenge", f).await;

    // Refresh tokens.
    let c6 = code(&mut s, "code for refresh", p(&conf.uid, "api read_user")).await;
    let t6 = token(&mut s, "tokens to refresh", with_client(ac(&c6), &conf.uid, Some(&conf.secret))).await;
    let (at6, rt6) = (tok(&t6, "access_token"), tok(&t6, "refresh_token"));
    let rf = |r: &str| vec![("grant_type", "refresh_token".to_string()), ("refresh_token", r.to_string())];
    token(&mut s, "refresh: no client", rf(&rt6)).await;
    token(&mut s, "refresh: no secret", with_client(rf(&rt6), &conf.uid, None)).await;
    token(&mut s, "refresh: missing token", with_client(vec![("grant_type", "refresh_token".into())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "refresh: unknown token", with_client(rf("nope"), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "refresh: other client", with_client(rf(&rt6), &public.uid, None)).await;
    let mut f = with_client(rf(&rt6), &conf.uid, Some(&conf.secret));
    f.push(("scope", "api sudo".into()));
    token(&mut s, "refresh: wider scope", f).await;
    let mut f = with_client(rf(&rt6), &conf.uid, Some(&conf.secret));
    f.push(("scope", "read_user".into()));
    let r1 = token(&mut s, "refresh: narrower scope", f).await;
    s.step("old access token after refresh", Method::GET, "/user", Some(&format!("Bearer {at6}")), json!(null), "user").await;
    s.step_web_req("old token info after refresh", Web::get("/oauth/token/info").bearer(&at6)).await;
    token(&mut s, "refresh: old token again", with_client(rf(&rt6), &conf.uid, Some(&conf.secret))).await;
    let rt7 = tok(&r1, "refresh_token");
    let r2 = token(&mut s, "refresh: keeps the narrower scope", with_client(rf(&rt7), &conf.uid, Some(&conf.secret))).await;
    s.step("refreshed token", Method::GET, "/user", Some(&format!("Bearer {}", tok(&r2, "access_token"))), json!(null), "user").await;
    let prt = tok(&pt, "refresh_token");
    token(&mut s, "refresh: public client", with_client(rf(&prt), &public.uid, None)).await;

    // Password (resource owner credentials).
    let pwg = |u: &str, pw: &str| vec![("grant_type", "password".to_string()), ("username", u.to_string()), ("password", pw.to_string())];
    let pw1 = token(&mut s, "password", with_client(pwg(&ana, PASSWORD), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "password: no client", pwg(&ana, PASSWORD)).await;
    token(&mut s, "password: public client", with_client(pwg(&ana, PASSWORD), &public.uid, None)).await;
    token(&mut s, "password: client without secret", with_client(pwg(&ana, PASSWORD), &conf.uid, None)).await;
    token(&mut s, "password: wrong secret", with_client(pwg(&ana, PASSWORD), &conf.uid, Some("gloas-nope"))).await;
    token(&mut s, "password: email login", with_client(pwg(&format!("{ana}@example.com"), PASSWORD), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "password: wrong password", with_client(pwg(&ana, "wrong"), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "password: unknown user", with_client(pwg("nobody-at-all", PASSWORD), &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "password: no password", with_client(vec![("grant_type", "password".into()), ("username", ana.clone())], &conf.uid, Some(&conf.secret))).await;
    let mut f = with_client(pwg(&ana, PASSWORD), &conf.uid, Some(&conf.secret));
    f.push(("scope", "read_user openid".into()));
    token(&mut s, "password: scope", f).await;
    let mut f = with_client(pwg(&ana, PASSWORD), &conf.uid, Some(&conf.secret));
    f.push(("scope", "sudo".into()));
    token(&mut s, "password: scope the app lacks", f).await;
    let mut f = pwg(&ana, PASSWORD);
    f.push(("scope", "read_user".into()));
    token(&mut s, "password: no client, scope", f).await;
    s.step("block", POST, &format!("/users/{blk_id}/block"), Some(&admin), json!(null), "user").await;
    token(&mut s, "password: blocked user", with_client(pwg(&blk, PASSWORD), &conf.uid, Some(&conf.secret))).await;

    // Client credentials and other grants.
    token(&mut s, "client credentials", vec![("grant_type", "client_credentials".into()), ("client_id", conf.uid.clone()), ("client_secret", conf.secret.clone()), ("scope", "api".into())]).await;
    token(&mut s, "client credentials: wrong secret", vec![("grant_type", "client_credentials".into()), ("client_id", conf.uid.clone()), ("client_secret", "gloas-nope".into())]).await;
    token(&mut s, "client credentials: public client", vec![("grant_type", "client_credentials".into()), ("client_id", public.uid.clone())]).await;
    token(&mut s, "implicit grant", with_client(vec![("grant_type", "implicit".into())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "unknown grant", with_client(vec![("grant_type", "magic".into())], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "no grant", with_client(vec![], &conf.uid, Some(&conf.secret))).await;
    token(&mut s, "nothing", vec![]).await;
    s.step_web_req("token by GET", Web::get("/oauth/token")).await;

    // Token info and introspection.
    let pat = tok(&pw1, "access_token");
    let prf = tok(&pw1, "refresh_token");
    s.step_web_req("info", Web::get("/oauth/token/info").bearer(&pat)).await;
    s.step_web_req("info by param", Web::get(&format!("/oauth/token/info?access_token={pat}"))).await;
    s.step_web_req("info without token", Web::get("/oauth/token/info")).await;
    s.step_web_req("info unknown token", Web::get("/oauth/token/info").bearer("nope")).await;
    s.step_web_req("info with a refresh token", Web::get("/oauth/token/info").bearer(&prf)).await;
    let intro = |t: &str| vec![("token", t.to_string())];
    let introspect = async |s: &mut Scenario, label: &str, w: Web| s.step_web_req(label, w).await;
    let form = |v: Vec<(&str, String)>| v.iter().map(|(k, x)| (k.to_string(), x.clone())).collect::<Vec<_>>();
    let mut w = Web::post("/oauth/introspect");
    w.form = form(with_client(intro(&pat), &conf.uid, Some(&conf.secret)));
    introspect(&mut s, "introspect", w).await;
    let mut w = Web::post("/oauth/introspect").basic(&conf.uid, &conf.secret);
    w.form = form(intro(&prf));
    introspect(&mut s, "introspect refresh token", w).await;
    let mut w = Web::post("/oauth/introspect").bearer(&pat);
    w.form = form(intro(&pat));
    introspect(&mut s, "introspect with bearer", w).await;
    let mut w = Web::post("/oauth/introspect");
    w.form = form(intro(&pat));
    introspect(&mut s, "introspect without client", w).await;
    let mut w = Web::post("/oauth/introspect");
    w.form = form(with_client(intro(&pat), &public.uid, None));
    introspect(&mut s, "introspect by public client", w).await;
    let mut w = Web::post("/oauth/introspect");
    w.form = form(with_client(intro("nope"), &conf.uid, Some(&conf.secret)));
    introspect(&mut s, "introspect unknown", w).await;

    // Revocation.
    let revoke = async |s: &mut Scenario, label: &str, f: Vec<(&str, String)>| {
        let mut w = Web::post("/oauth/revoke");
        w.form = f.iter().map(|(k, x)| (k.to_string(), x.clone())).collect();
        s.step_web_req(label, w).await
    };
    revoke(&mut s, "revoke: no client", intro(&pat)).await;
    revoke(&mut s, "revoke: other client", with_client(intro(&pat), &public.uid, None)).await;
    revoke(&mut s, "revoke: unknown token", with_client(intro("nope"), &conf.uid, Some(&conf.secret))).await;
    revoke(&mut s, "revoke: no token", with_client(vec![], &conf.uid, Some(&conf.secret))).await;
    let mut f = with_client(intro(&prf), &conf.uid, Some(&conf.secret));
    f.push(("token_type_hint", "refresh_token".into()));
    revoke(&mut s, "revoke refresh token", f).await;
    s.step("access token after its refresh token is revoked", Method::GET, "/user", Some(&format!("Bearer {pat}")), json!(null), "user").await;
    token(&mut s, "refresh after revoke", with_client(rf(&prf), &conf.uid, Some(&conf.secret))).await;
    let pw2 = token(&mut s, "another password token", with_client(pwg(&ana, PASSWORD), &conf.uid, Some(&conf.secret))).await;
    let (pat2, prf2) = (tok(&pw2, "access_token"), tok(&pw2, "refresh_token"));
    revoke(&mut s, "revoke access token", with_client(intro(&pat2), &conf.uid, Some(&conf.secret))).await;
    s.step("after revoke", Method::GET, "/user", Some(&format!("Bearer {pat2}")), json!(null), "user").await;
    s.step_web_req("info after revoke", Web::get("/oauth/token/info").bearer(&pat2)).await;
    token(&mut s, "refresh a revoked access token's refresh token", with_client(rf(&prf2), &conf.uid, Some(&conf.secret))).await;
    revoke(&mut s, "revoke again", with_client(intro(&pat2), &conf.uid, Some(&conf.secret))).await;
    let ppt = tok(&pt, "access_token");
    revoke(&mut s, "revoke: public client", with_client(intro(&ppt), &public.uid, None)).await;
    s.step("public token after revoke", Method::GET, "/user", Some(&format!("Bearer {ppt}")), json!(null), "user").await;
    s.oauth_clear_instance_applications().await;
    s.finish();
}
