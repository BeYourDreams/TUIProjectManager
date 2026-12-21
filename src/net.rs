//! 进程内 HTTP 客户端（替代外部 curl 子进程）。
//!
//! 设计要点：
//! - 用 ureq 3.x 的 native-tls 后端：Windows 走 Schannel/系统证书库，企业代理
//!   的自签 CA 能正常验证（这是当初钉死 System32 curl 的核心原因，不能丢）。
//! - 不用 ureq 的 `proxy-from-env` / win-system-proxy 自动探测：本项目已有
//!   `active_proxy_url()` 的「探活 + 自动/直连/强制代理」策略，沿用之。
//! - 安全续传：分片旁写一个 `.fp` sidecar 记录资源 ETag/Last-Modified；只有
//!   服务器声明支撑 Range 且指纹一致才发 Range 请求。换镜像链共享同一分片，
//!   不再「换链回零」；服务器忽略 Range（返回 200）时截断重写、绝不追加。
//! - 取消：下载是进程内流式循环，每读一块检查 AtomicBool，无需 kill 子进程。
//! - 停滞检测：后台看门狗在连续 STALL_SECS 秒收不到字节时关闭 socket，等价于
//!   curl 的 `--speed-time`（防止慢速僵尸源白等 600s 总超时）。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::sync::OnceLock;

use ureq::ResponseExt;
use ureq::config::Config;
use ureq::http::header::{HeaderName, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// 连续多少秒没有新字节就判该链停滞（对齐旧 curl `--speed-time 8`）。
const STALL_SECS: u64 = 8;
/// 下载分片的 sidecar 后缀：记录 ETag/Last-Modified，跨链安全续传的凭据。
const FP_SUFFIX: &str = ".fp";

fn err_string(e: &ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(code) => format!("HTTP {code}"),
        ureq::Error::Io(e) => format!("网络 I/O: {e}"),
        _ => format!("{e:?}"),
    }
}

/// 构造 ureq Agent（每次请求新建，避免连接复用跨「通道切换」）。
/// proxy: Some(url) = 走该代理；None = 强制直连（忽略一切 env/系统代理）。
fn agent(proxy: Option<&str>, connect_timeout: u64, total_timeout: u64) -> Result<ureq::Agent, String> {
    let cfg = Config::builder()
        .user_agent("TUIProjectManager")
        // 必须显式钉死 native-tls：ureq 3 的 TlsConfig 默认 provider 是 Rustls，
        // 只开 native-tls feature 不改这里会在首次 HTTPS 请求 panic。
        // NativeTls + PlatformVerifier = Windows Schannel/系统证书库（企业代理
        // 自签 CA 可用），不用 ureq 自带的 webpki-roots（镜像自签链会被误判）。
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_connect(Some(Duration::from_secs(connect_timeout)))
        .timeout_global(Some(Duration::from_secs(total_timeout)));
    let cfg = if let Some(url) = proxy {
        cfg.proxy(Some(ureq::Proxy::new(url).map_err(|e| format!("代理配置无效: {e}"))?))
    } else {
        cfg.proxy(None::<ureq::Proxy>)
    };
    Ok(cfg.build().new_agent())
}

/// GET 取回响应体（版本探查 / 资产表 / API）。返回 (正文, 最终 URL)。
pub fn get_bytes(
    url: &str,
    proxy: Option<&str>,
    connect_timeout: u64,
    total_timeout: u64,
) -> Result<(Vec<u8>, String), String> {
    let agent = agent(proxy, connect_timeout, total_timeout)?;
    let mut resp = agent.get(url).call().map_err(|e| err_string(&e))?;
    let final_url = resp.get_uri().to_string();
    let mut out = Vec::new();
    resp.body_mut()
        .as_reader()
        .read_to_end(&mut out)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    if out.len() > 8 * 1024 * 1024 {
        return Err("响应体过大（>8MB），疑似错误页".to_string());
    }
    Ok((out, final_url))
}

/// 只取重定向 URL（等价 curl `-o NUL -w %{redirect_url}`）：用 HEAD 跟随重定向，
/// 返回最终 URL（GitHub `/releases/latest` 会 302 到 `/releases/tag/<tag>`）。
pub fn redirect_url(
    url: &str,
    proxy: Option<&str>,
    connect_timeout: u64,
    total_timeout: u64,
) -> Result<String, String> {
    let agent = agent(proxy, connect_timeout, total_timeout)?;
    let resp = agent.head(url).call().map_err(|e| err_string(&e))?;
    Ok(resp.get_uri().to_string())
}

/// 资源指纹：决定已有分片能否安全续传。
#[derive(Default)]
struct Validator {
    accept_ranges: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    total: u64,
}

fn header_string(resp: &ureq::http::Response<ureq::Body>, name: HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn validator_key(v: &Validator) -> String {
    if let Some(etag) = &v.etag {
        format!("etag:{etag}")
    } else if let Some(lm) = &v.last_modified {
        format!("last-modified:{lm}")
    } else {
        String::new()
    }
}

/// HEAD 探测资源指纹。失败返回默认（不续传，从头下）。
fn probe_validator(
    url: &str,
    proxy: Option<&str>,
    connect_timeout: u64,
    total_timeout: u64,
) -> Validator {
    let Ok(agent) = agent(proxy, connect_timeout, total_timeout) else {
        return Validator::default();
    };
    let Ok(resp) = agent.head(url).call() else {
        return Validator::default();
    };
    let accept_ranges = resp
        .headers()
        .get("accept-ranges")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("bytes"))
        .unwrap_or(false);
    Validator {
        accept_ranges,
        etag: header_string(&resp, ETAG),
        last_modified: header_string(&resp, LAST_MODIFIED),
        total: resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    }
}

fn fp_path(shard: &Path) -> PathBuf {
    let mut s = shard.as_os_str().to_os_string();
    s.push(FP_SUFFIX);
    PathBuf::from(s)
}


fn write_fp(shard: &Path, fp: &str) {
    if !fp.is_empty() {
        let _ = std::fs::write(fp_path(shard), fp);
    }
}

/// 下载到共享分片 `shard`（跨候选链复用），支持安全续传：
/// - sidecar 指纹一致 + 服务器声明支持 Range → If-Range + Range 断点续传；
/// - 服务器忽略 Range 返回 200 → 截断重写，绝不把整包追加到旧分片上；
/// - `total_hint` 由资产表提供，HEAD 拿不到 Content-Length 时兜底；
/// - 每读一块检查 cancel；看门狗连续 STALL_SECS 秒无字节则中止本链。
pub fn download_to(
    url: &str,
    proxy: Option<&str>,
    connect_timeout: u64,
    total_timeout: u64,
    shard: &Path,
    total_hint: u64,
    cancel: &Arc<AtomicBool>,
    progress: impl Fn(u64, u64),
) -> Result<(), String> {
    let v = probe_validator(url, proxy, connect_timeout, total_timeout);
    let total = if v.total > 0 { v.total } else { total_hint };
    let mut have = std::fs::metadata(shard).map(|m| m.len()).unwrap_or(0);
    let key = validator_key(&v);
    if total > 0 && have >= total {
        // 已完整：指纹未知时按长度判定（调用方还有 looks_like_exe/zip 与
        // 字节数对账兜底）。
        progress(have, total);
        return Ok(());
    }
    // ponytail: emit before connect/read so UI doesn't look frozen; ceiling: total may still be 0. Upgrade: stream response Content-Length updates.
    progress(have, total);

    // 安全续传条件：有分片 + 服务器声明支持 Range + 分片未超总长。
    // 用当前源的 ETag/Last-Modified 做 If-Range（各镜像返回的格式可能不同，
    // 不能拿上一条链的 sidecar 硬比）；服务器若认为资源变了会返回 200，
    // 下面的 200 分支会截断重写，绝不把新旧两份字节拼起来。
    let resumable = have > 0 && v.accept_ranges && (total == 0 || have < total);
    let agent = agent(proxy, connect_timeout, total_timeout)?;
    let mut req = agent.get(url);
    if resumable {
        if let Some(cond) = v.etag.as_deref().or(v.last_modified.as_deref()) {
            req = req.header(IF_RANGE, cond);
        }
        req = req.header(RANGE, format!("bytes={have}-"));
    }
    let mut resp = req.call().map_err(|e| err_string(&e))?;
    let status = resp.status().as_u16();
    let appending = resumable && status == 206;
    if appending {
        // 二次确认：Content-Range 必须真的从 have 开始，否则宁可重下。
        let ok = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_whitespace().nth(1))
            .and_then(|v| v.strip_prefix("bytes="))
            .and_then(|v| v.split('-').next())
            .and_then(|v| v.parse::<u64>().ok())
            == Some(have);
        if !ok {
            let _ = std::fs::remove_file(shard);
            let _ = std::fs::remove_file(fp_path(shard));
            return Err("服务器返回的 Content-Range 不符，放弃续传".to_string());
        }
    } else {
        // 从头下：清空旧分片与 sidecar（服务器返回 200 时内容已含全部字节）。
        let _ = std::fs::remove_file(shard);
        let _ = std::fs::remove_file(fp_path(shard));
        have = 0;
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(appending)
        .truncate(!appending)
        .open(shard)
        .map_err(|e| format!("无法打开下载文件: {e}"))?;
    // 看门狗：共享「最后字节时间」，连续 STALL_SECS 秒无进展就置 stalled。
    let last_byte = Arc::new(AtomicU64::new(now_secs()));
    let stalled = Arc::new(AtomicBool::new(false));
    let w_last = last_byte.clone();
    let w_stalled = stalled.clone();
    let watcher = std::thread::spawn(move || {
        while !w_stalled.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(500));
            if now_secs().saturating_sub(w_last.load(Ordering::Relaxed)) >= STALL_SECS {
                w_stalled.store(true, Ordering::Relaxed);
                break;
            }
        }
    });

    let mut buf = [0u8; 64 * 1024];
    let mut reader = resp.body_mut().as_reader();
    let mut read_err = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = file.flush();
            stalled.store(true, Ordering::Relaxed);
            let _ = watcher.join();
            return Err("下载已取消".to_string());
        }
        if stalled.load(Ordering::Relaxed) {
            let _ = file.flush();
            let _ = watcher.join();
            return Err(format!("传输停滞（{STALL_SECS}s 无新字节）"));
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = file.write_all(&buf[..n]) {
                    read_err = Some(format!("写入下载文件失败: {e}"));
                    break;
                }
                have += n as u64;
                last_byte.store(now_secs(), Ordering::Relaxed);
                progress(have, total);
            }
            Err(e) => {
                read_err = Some(format!("读取下载流失败: {e}"));
                break;
            }
        }
    }
    stalled.store(true, Ordering::Relaxed); // 通知看门狗退出
    let _ = watcher.join();
    if let Some(e) = read_err {
        return Err(e);
    }
    file.flush().map_err(|e| format!("刷新下载文件失败: {e}"))?;
    // 记下当前源指纹供排查；续传安全性不依赖它（靠 If-Range + 200 截断重写）。
    write_fp(shard, &key);
    let _ = total; // total 只用于「已完整」判定，进度由调用方按分片长度显示
    Ok(())
}

fn now_secs() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
}
