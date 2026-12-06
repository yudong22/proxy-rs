//! Ignored live check: the account-pool model fetch and quota refresh against
//! the real gateway. Run with: cargo test --test live_antigravity_pool -- --ignored --nocapture
use proxy_rs::admin;

#[tokio::test]
#[ignore = "hits the real Google gateway with a real credential"]
async fn live_pool_model_and_quota_refresh() {
    let client = reqwest::Client::new();
    let models = admin::fetch_antigravity_models(&client).await.unwrap();
    let n = models["models"].as_array().map(|a| a.len()).unwrap_or(0);
    eprintln!("source={} models={n}", models["source"]);
    assert!(n > 0);

    let id = proxy_rs::antigravity::load_credentials()
        .into_iter().find(|c| c.enabled).unwrap().id;
    let q = admin::refresh_antigravity_quota(&client, &id).await.unwrap();
    eprintln!("quota={:.1}%", q["remainingFraction"].as_f64().unwrap_or(0.0) * 100.0);

    let all = admin::refresh_all_antigravity_quotas(&client).await.unwrap();
    eprintln!("all: {}/{} ok", all["ok"], all["total"]);
}
