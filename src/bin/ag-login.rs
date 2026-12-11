//! Small helper to log an Antigravity (Google) account into the pool.
//!
//! Google never hands out a refresh token directly — it must be obtained from
//! an OAuth consent. This tool does the two tedious steps for you:
//!
//!   1. Print a Google consent URL (with PKCE). Open it, sign in, approve; the
//!      browser then redirects to a `localhost:51121/oauth-callback?code=…`
//!      page that fails to load — that is expected. Copy the **whole URL** (or
//!      just the `code` value) from the address bar.
//!   2. Paste it here. The tool exchanges it, resolves the Cloud Code project,
//!      and stores the account in `~/.proxy-rs/antigravity-credentials.json`,
//!      the same file the app reads.
//!
//! Usage:
//!   cargo run --bin ag-login                  # interactive
//!   cargo run --bin ag-login -- --label 小号  # with a label
//!   cargo run --bin ag-login -- --redirect http://localhost:51121/oauth-callback
//!
//! After it prints「已写入」, restart the app (or it picks it up on next start)
//! and models are served under the `antigravity/<model>` prefix.

use std::io::{self, Write};
use std::time::Duration;

fn prompt(msg: &str) -> io::Result<String> {
    print!("{msg}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Pull the `code` out of a pasted redirect URL, or accept a bare code.
fn extract_code(input: &str) -> String {
    let input = input.trim();
    if let Some(idx) = input.find("code=") {
        let rest = &input[idx + 5..];
        let end = rest.find('&').unwrap_or(rest.len());
        let code = &rest[..end];
        // Google sometimes wraps the code in `code%3D…%26…` if double-encoded;
        // the common case is plain. Percent-decode `%2F`/`%3D` just in case.
        return url_decode(code);
    }
    input.to_string()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut label = String::new();
    let mut redirect: Option<String> = None;
    let mut print_pair = false;
    let mut code_arg: Option<String> = None;
    let mut verifier_arg: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--label" | "-l" => {
                i += 1;
                label = args.get(i).cloned().unwrap_or_default();
            }
            "--redirect" | "-r" => {
                i += 1;
                redirect = args.get(i).cloned();
            }
            "--print-pair" => print_pair = true,
            "--code" => {
                i += 1;
                code_arg = args.get(i).cloned();
            }
            "--verifier" => {
                i += 1;
                verifier_arg = args.get(i).cloned();
            }
            "--help" | "-h" => {
                println!("用法: ag-login [--label 备注] [--redirect URI] [--print-pair]");
                println!("       ag-login --code <回调URL或code> --verifier <VERIFIER> [--label 备注]");
                println!("  --print-pair  只输出 URL 和 verifier（供外部换 token），不等待输入");
                println!("  --code/--verifier  用已知的授权码和 verifier 直接换 token（非交互）");
                return Ok(());
            }
            _ => {}
        }
        i += 1;
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    // Non-interactive: exchange a known code with a known verifier.
    if let (Some(code), Some(verifier)) = (code_arg, verifier_arg) {
        return finish_exchange(&client, extract_code(&code), verifier, redirect, &label).await;
    }

    let auth = proxy_rs::antigravity::build_authorize_url(redirect.as_deref())?;
    if print_pair {
        // Emit the three fields on their own lines so a caller can capture them.
        println!("URL={}", auth.url);
        println!("VERIFIER={}", auth.verifier);
        println!("REDIRECT_URI={}", auth.redirect_uri);
        return Ok(());
    }
    println!("\n=== 第 1 步：在浏览器打开下面的链接并登录 Google 账号 ===");
    println!("\n{}\n", auth.url);
    println!("登录并「允许」后，浏览器会跳转到 {}?code=…", auth.redirect_uri);
    println!("该页面打不开是正常的。请把地址栏的【完整 URL】复制下来（或只复制 code= 后面那一串）。\n");

    let pasted = prompt("=== 第 2 步：粘贴完整回调 URL 或 code 后回车 ===\n> ")?;
    if pasted.is_empty() {
        anyhow::bail!("没有输入内容，已退出");
    }
    finish_exchange(&client, extract_code(&pasted), auth.verifier, Some(auth.redirect_uri), &label).await
}

/// Exchange a code with a known verifier, then store the account.
async fn finish_exchange(
    client: &reqwest::Client,
    code: String,
    verifier: String,
    redirect: Option<String>,
    label: &str,
) -> anyhow::Result<()> {
    if code.is_empty() || !code.starts_with("4/") {
        // Google auth codes start with "4/". A mismatch is a strong hint the
        // paste was wrong, but do not hard-block (other clients may differ).
        eprintln!("⚠️  code 看起来不像是 Google 授权码（通常以 4/ 开头），仍尝试交换…");
    }
    let redirect_uri = redirect
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://localhost:51121/oauth-callback".to_string());
    let input = proxy_rs::antigravity::LoginInput::AuthCode {
        code,
        verifier,
        redirect_uri,
    };

    println!("\n正在换取 token 并发现项目…");
    match proxy_rs::antigravity::exchange_and_build(client, input, label).await {
        Ok(cred) => {
            println!("\n✅ 已写入账号池：");
            println!("   id       = {}", cred.id);
            println!("   email    = {}", cred.email);
            println!("   project  = {}", if cred.project_id.is_empty() { "（未发现）" } else { &cred.project_id });
            println!("   access   = {}", cred.masked_token());
            if cred.project_id.is_empty() {
                if !cred.last_error.is_empty() {
                    println!("   ⚠️  项目发现失败: {}", cred.last_error);
                }
                println!("   → 账号已保存，可在 App 里点「刷新」重试项目发现。");
            }
            println!("\n存储位置: {}", proxy_rs::antigravity::credentials_path().display());
            println!("重启 App 后在「Antigravity 账号」列表即可看到；调用时用 antigravity/<模型> 作为模型名。");
        }
        Err(e) => {
            eprintln!("\n❌ 登录失败: {e}");
            eprintln!("常见原因：");
            eprintln!("  - 链接过期（授权码约 10 分钟有效），重新运行本工具生成新链接");
            eprintln!("  - code 复制不完整（务必从 code= 复制到 & 之前）");
            eprintln!("  - redirect_uri 或 verifier 与生成链接时不一致");
            std::process::exit(1);
        }
    }
    Ok(())
}
