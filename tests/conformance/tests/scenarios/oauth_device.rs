//! The OAuth device authorization grant (RFC 8628): a device asks for a code
//! (`/oauth/authorize_device`), the user confirms it in the browser (`/oauth/device`), and the
//! device polls `/oauth/token` until it gets a token.

use labrat_conformance::Scenario;
use labrat_conformance::oauth::{AppSpec, Owner, PASSWORD, Web};
use reqwest::Method;
use serde_json::json;

const DEVICE: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[tokio::test]
async fn oauth_device() {
    let mut s = Scenario::new("oauth_device").await;
    s.oauth_clear_instance_applications().await;
    let (_, ana, _) = s.oauth_user("ana", false).await;
    let (_, bob, _) = s.oauth_user("bob", false).await;
    let api_app = s.oauth_app("api app", "Api", "http://cb.example/cb", "read_user api", false).await;
    s.settle().await;
    let ana_s = s.web_sign_in(&ana, PASSWORD).await;
    let bob_s = s.web_sign_in(&bob, PASSWORD).await;
    let dev_name = s.name("Device");
    let dev = s.web_application(&ana_s, Owner::User, AppSpec { name: &dev_name, redirect_uri: "http://cb.example/cb", scopes: &["read_user", "api"], confidential: false, device_code: true, trusted: false }).await;
    let conf_name = s.name("DeviceConf");
    let conf = s.web_application(&ana_s, Owner::User, AppSpec { name: &conf_name, redirect_uri: "http://cb.example/cb", scopes: &["read_user"], confidential: true, device_code: true, trusted: false }).await;
    let ask = async |s: &mut Scenario, label: &str, form: &[(&str, &str)]| s.step_web_req(label, Web::post("/oauth/authorize_device").form(form).cache_headers()).await;
    let poll = async |s: &mut Scenario, label: &str, code: &str, client: &str, secret: Option<&str>| {
        let mut f = vec![("grant_type", DEVICE), ("device_code", code), ("client_id", client)];
        if let Some(x) = secret {
            f.push(("client_secret", x));
        }
        s.oauth_token(label, &f).await
    };

    // Asking for a code.
    ask(&mut s, "no client", &[("scope", "read_user")]).await;
    ask(&mut s, "unknown client", &[("client_id", "0000"), ("scope", "read_user")]).await;
    ask(&mut s, "app without the device flow", &[("client_id", &api_app.uid), ("scope", "read_user")]).await;
    ask(&mut s, "scope the app lacks", &[("client_id", &dev.uid), ("scope", "sudo")]).await;
    ask(&mut s, "unknown scope", &[("client_id", &dev.uid), ("scope", "nonsense")]).await;
    ask(&mut s, "no scope", &[("client_id", &dev.uid)]).await;
    ask(&mut s, "confidential without secret", &[("client_id", &conf.uid), ("scope", "read_user")]).await;
    ask(&mut s, "confidential with secret", &[("client_id", &conf.uid), ("client_secret", &conf.secret), ("scope", "read_user")]).await;
    let d = ask(&mut s, "device code", &[("client_id", &dev.uid), ("scope", "read_user api")]).await;
    let code = d.get("device_code").as_str().unwrap_or_default().to_string();
    let user_code = d.get("user_code").as_str().unwrap_or_default().to_string();

    // Polling before the user confirms.
    poll(&mut s, "pending", &code, &dev.uid, None).await;
    poll(&mut s, "too fast", &code, &dev.uid, None).await;
    s.wait_recording(5500).await;
    poll(&mut s, "pending after the interval", &code, &dev.uid, None).await;
    poll(&mut s, "wrong client", &code, &api_app.uid, None).await;
    poll(&mut s, "unknown code", "nope", &dev.uid, None).await;
    s.oauth_token("no code", &[("grant_type", DEVICE), ("client_id", &dev.uid)]).await;

    // The browser side.
    s.step_web_req("device page anonymously", Web::get("/oauth/device")).await;
    s.step_web_req("device page", Web::get("/oauth/device").session(&bob_s)).await;
    s.step_web_req("device page with code", Web::get(&format!("/oauth/device?user_code={user_code}")).session(&bob_s)).await;
    s.step_web_req("confirm unknown code", Web::post("/oauth/device/confirm").session(&bob_s).field("user_code", "NOPE1234")).await;
    s.step_web_req("confirm", Web::post("/oauth/device/confirm").session(&bob_s).field("user_code", &user_code)).await;
    s.step_web_req("authorize unknown code", Web::post("/oauth/device").session(&bob_s).field("user_code", "NOPE1234")).await;
    s.step_web_req("page after unknown code", Web::get("/oauth/device").session(&bob_s)).await;
    s.step_web_req("authorize unknown code as json", Web::post("/oauth/device").session(&bob_s).accept("application/json").field("user_code", "NOPE1234")).await;
    s.step_web_req("authorize", Web::post("/oauth/device").session(&bob_s).field("user_code", &user_code)).await;
    s.step_web_req("page after authorize", Web::get("/oauth/device").session(&bob_s)).await;
    s.step_web_req("authorize again", Web::post("/oauth/device").session(&bob_s).field("user_code", &user_code)).await;
    s.step_web_req("page after authorize again", Web::get("/oauth/device").session(&bob_s)).await;

    // The device gets its token, once.
    s.wait_recording(5500).await;
    let t = poll(&mut s, "token", &code, &dev.uid, None).await;
    let at = t.get("access_token").as_str().unwrap_or_default().to_string();
    s.step("device token", Method::GET, "/user", Some(&format!("Bearer {at}")), json!(null), "user").await;
    s.step_web_req("device token info", Web::get("/oauth/token/info").bearer(&at)).await;
    s.wait_recording(5500).await;
    poll(&mut s, "token again", &code, &dev.uid, None).await;
    let rt = t.get("refresh_token").as_str().unwrap_or_default().to_string();
    s.oauth_token("refresh a device token", &[("grant_type", "refresh_token"), ("refresh_token", &rt), ("client_id", &dev.uid)]).await;

    // A confidential client polls with its secret; JSON confirmation.
    let c = ask(&mut s, "confidential device code", &[("client_id", &conf.uid), ("client_secret", &conf.secret), ("scope", "read_user")]).await;
    let ccode = c.get("device_code").as_str().unwrap_or_default().to_string();
    let cuser = c.get("user_code").as_str().unwrap_or_default().to_string();
    s.step_web_req("authorize as json", Web::post("/oauth/device").session(&ana_s).accept("application/json").field("user_code", &cuser)).await;
    s.wait_recording(5500).await;
    poll(&mut s, "confidential without secret", &ccode, &conf.uid, None).await;
    poll(&mut s, "confidential token", &ccode, &conf.uid, Some(&conf.secret)).await;

    // A code nobody confirms expires after five minutes.
    let e = ask(&mut s, "code to expire", &[("client_id", &dev.uid), ("scope", "read_user")]).await;
    let ecode = e.get("device_code").as_str().unwrap_or_default().to_string();
    let euser = e.get("user_code").as_str().unwrap_or_default().to_string();
    s.wait_recording(301_000).await;
    poll(&mut s, "expired", &ecode, &dev.uid, None).await;
    s.step_web_req("authorize expired", Web::post("/oauth/device").session(&bob_s).field("user_code", &euser)).await;
    s.step_web_req("page after expired", Web::get("/oauth/device").session(&bob_s)).await;
    s.oauth_clear_instance_applications().await;
    s.finish();
}
