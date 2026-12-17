//! 桌面开发用二进制。
//!
//! ```sh
//! just web build   # 先构建前端（debug 从磁盘读，release 才嵌进 .so）
//! just dev         # cargo run --bin agent-dev
//! ```
//!
//! 打开 <http://127.0.0.1:8787> 就是完整 App —— 和手机上 WebView 看到的
//! 是同一份东西。这是 D3（同源 localhost）最大的好处。

use anyhow::Context;

/// 注意：**不用 `#[tokio::main]`**。那个宏按 CPU 核数开 worker（这台机器 32 核
/// → 33 个线程），而核心里全是等 IO 的活。runtime 由 `agent_core::runtime()`
/// 统一构造（和安卓同一条路径、同一个线程预算）。
fn main() -> anyhow::Result<()> {
    agent_core::init_tracing();
    agent_core::runtime()?.block_on(run())
}

async fn run() -> anyhow::Result<()> {
    let port: u16 = std::env::var("AGENT_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8787);

    // 这台机器（这个用户）上只跑一个核心。两个宿主核心不会有任何报错，但会静默地
    // 互相干扰（mDNS 同名服务互相挤掉、两边写库时内存态互相覆盖），所以抢不到
    // 就直接不起，并把现在跑着的那个说清楚。见 `agent_core::single`。
    let _single = match agent_core::single::acquire(&agent_core::single::default_path(), port) {
        Ok(g) => g,
        Err(who) => {
            eprintln!();
            eprintln!("  已经有核心在跑了：{}", who.describe());
            eprintln!("  这台机器上只允许一个 —— 两个会静默地互相干扰：mDNS 广播互相挤掉、");
            eprintln!("  会话库的内存态互相覆盖（两边都不报错，只是行为怪）。先停掉它再起：");
            eprintln!(
                "    {}",
                who.kill_hint()
                    .unwrap_or_else(|| "kill <那个核心的 pid>".into())
            );
            eprintln!(
                "  确实要同时跑两个（DOM 审计 / 基准测试）：{}=1",
                agent_core::single::MULTI_ENV
            );
            eprintln!();
            std::process::exit(2);
        }
    };

    let core = agent_core::Core::desktop();

    // 听在哪：桌面默认对局域网开放（0.0.0.0）—— 手机 App 的「选择机器」
    // 能自动找到这台、输一次配对码就能用它。只想自己用：`AGENT_BIND=127.0.0.1`。
    let bind: std::net::IpAddr = match std::env::var("AGENT_BIND") {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse()
            .with_context(|| format!("AGENT_BIND={v} 不是 IP 地址"))?,
        _ => std::net::Ipv4Addr::UNSPECIFIED.into(),
    };
    let lan = !bind.is_loopback();
    // 凭据：只在本机时默认不设防（只有自己在用）；设了 AGENT_TOKEN 就和手机上
    // 一样要凭据。**听在局域网上就必须有** —— 不然同一个 Wi-Fi 里谁都能在这台
    // 电脑上跑命令（桌面下就是你的真机器）。没给的话用库里那把（桌面
    // 有库，重启不变，手机上收藏的地址一直能用），没库就现编一把。
    let env_token = std::env::var("AGENT_TOKEN").ok().filter(|t| !t.is_empty());
    // 凭据是给局域网的；电脑自己（loopback）照旧免登录 —— 自己给了 AGENT_TOKEN
    // 的意思是「本机也要」，那就不放行。
    //
    // 只听本机（`AGENT_BIND=127.0.0.1`）时更是必须放行：那时**谁都进不来**，
    // 又不会有 token（下面 `(None, false)` 那条），不放行的话这个核心自己就把
    // 自己锁在外面了 —— 所有请求 401，连 `/api/health` 都过不去（实测踩到）。
    core.state
        .trust_loopback
        .store(env_token.is_none(), std::sync::atomic::Ordering::Relaxed);
    let token = match (env_token, lan) {
        (Some(t), _) => Some(t),
        (None, true) => Some(
            core.state
                .auth()
                .token
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()),
        ),
        (None, false) => None,
    };
    core.state.set_token(token.clone());
    let actual = core
        .serve_on(bind, port)
        .await
        .context("启动 HTTP 服务失败")?;

    println!();
    println!("  android-agent core v{}", agent_core::VERSION);
    let trusted = core
        .state
        .trust_loopback
        .load(std::sync::atomic::Ordering::Relaxed);
    match &token {
        Some(t) if !trusted => println!("  → http://127.0.0.1:{actual}/auth?t={t}"),
        _ => println!("  → http://127.0.0.1:{actual}"),
    }
    let ext_dir = agent_core::desktop::browser_extension_dir();
    println!(
        "  → 浏览器扩展目录：{}（首次在 Chrome 加载一次，后续自动热更新）",
        ext_dir.display()
    );
    if let Some(vd) = core.state.virtual_desktop() {
        let st = vd.status();
        if let Some(disp) = st.display.as_deref().filter(|_| st.active) {
            let mode = if st.vnc {
                "Web 远程桌面已就绪"
            } else {
                "仅 X11，无 VNC"
            };
            println!("  → 虚拟桌面：DISPLAY={disp}（{mode}）");
        } else if let Some(hint) = st.hint {
            println!("  ⚠️  {hint}");
        }
    } else if let Some(st) = agent_core::vdesktop::probe_status() {
        if st.available {
            println!("  → 虚拟桌面：按需启动（在 Web UI 顶栏点击远程桌面图标开启）");
        } else if let Some(hint) = st.hint {
            println!("  ⚠️  {hint}");
        }
    }
    // 局域网：广播自己 + 配对码（手机 App 的「选择机器」自动发现、第一次连时输码）。
    // `_advert` 活到 main 结束：Drop 就停广播
    let mut _advert = None;
    if lan {
        let pairing = std::sync::Arc::new(agent_core::desktop::Pairing::new());
        if let Ok(mut g) = core.state.pairing.write() {
            *g = Some(pairing.clone());
        }
        let name = agent_core::desktop::computer_name();
        let mut advert = agent_core::desktop::advertise(&name, actual, &core.state.instance_id());
        // 广播进程起来后**立刻退出**是常事（avahi-daemon 没跑、这个名字已经被这台
        // 机器上另一个核心占了），而它只往 stderr 说一句就不再出声 —— 不确认一下
        // 不确认一下的话，下面那句「手机上点「{name}」」就是空头支票。
        // 隔一下问一句，不在就把原因原样打出来。见 `desktop::Advert`。
        let quiet = match advert.as_mut() {
            Some(a) => {
                tokio::time::sleep(agent_core::desktop::ADVERT_SETTLE).await;
                a.failure()
            }
            None => {
                Some("系统里没有广播工具（Linux: avahi-publish-service，macOS: dns-sd）".into())
            }
        };
        _advert = advert;
        match quiet {
            None => println!(
                "  → 别的机器：侧栏底栏的机器标签 → 选择机器，点「{name}」，配对码 {}",
                pairing.code()
            ),
            Some(why) => {
                println!("  ⚠️  局域网广播没起来：{why}");
                println!(
                    "     别的机器就会看不到这台（App 上没有手动输入地址，电脑上的页面上有）；"
                );
                println!("     用浏览器打开下面的地址还能用。");
                println!(
                    "     起好系统的 mDNS 服务再重启核心（Linux: systemctl enable --now avahi-daemon）；"
                );
                println!("     这台机器上已经有另一个核心在广播的话，同名服务在 mDNS 里只能留一个 —— 别同时开两个。");
            }
        }
        // 出门在外：证书一直有（配对时手机就记下指纹，之后配上中继不用重新配对）。
        // 中继：环境变量 AGENT_RELAY / AGENT_RELAY_KEY 优先；没设就用手机交过来、记在
        // 数据目录里的那份（见 `remote.rs`、docs/12）。
        let remote_dir = agent_core::desktop::data_root().join("remote");
        let identity = agent_core::remote::Identity::load_or_create(&remote_dir)
            .context("准备这台电脑的 TLS 证书失败")?;
        let env = agent_core::remote::relay_from_env().unwrap_or_else(|e| {
            println!("  ⚠️  中继的环境变量不对：{e} —— 忽略它们");
            None
        });
        agent_core::remote::start(core.state.clone(), identity, env)?;
        let relay = core
            .state
            .remote
            .read()
            .ok()
            .and_then(|g| g.as_ref().and_then(|i| i.relay.clone()));
        match relay {
            Some(r) => println!("  → 出门在外：经中继 {}", r.addr),
            None => println!(
                "  → 出门在外：还没有中继 —— 手机在家连一次就会把它知道的中继交过来（见 docs/12）"
            ),
        }
        let ips: Vec<std::net::IpAddr> = if bind.is_unspecified() {
            lan_ips().into_iter().map(Into::into).collect()
        } else {
            vec![bind]
        };
        let t = token.as_deref().unwrap_or_default();
        if ips.is_empty() {
            println!("  → 手机上打开：http://<这台电脑的局域网 IP>:{actual}/auth?t={t}");
        }
        for ip in ips {
            println!("  → 手机上打开：http://{ip}:{actual}/auth?t={t}");
        }
        println!("    （明文 HTTP：只在自己信得过的 Wi-Fi 里用；地址里的 t= 就是钥匙。");
        println!("      只想自己用：AGENT_BIND=127.0.0.1）");
    }
    // 接着连上次那台（手机上是壳调 `resume_machine`，电脑上没人替我们做这件事）。
    //
    // 隧道端口尽量复用上次那个：浏览器那个标签停在 `http://localhost:<端口>`，
    // 核心重启（改了东西重跑）之后刷新一下就能接着用，不用回 `127.0.0.1` 再切一次。
    // 必须**在 serve 之后**：隧道要把 `/api/machines*` 转回本机核心，那时端口才定下来。
    if let Some(m) = core.state.machines() {
        // 误报：这个 clone 就是要给下面的 `move` 异步块用的（上面那个 `m`
        // 后面 `watch_own_turns` 还要用）
        #[allow(clippy::redundant_clone)]
        let m = m.clone();
        // 本机自己跑完的回合也要提醒（连着别的机器时它自己不发，见 `watch_own_turns`）
        m.watch_own_turns();
        tokio::spawn(async move {
            if let Some(c) = m.resume().await {
                println!("  → 接着连「{}」：http://localhost:{}", c.name, c.port);
            }
        });
    }

    // 局域网里找别的核心（电脑↔电脑也能在界面上换机器，见 docs/11）。
    // 找到的报给核心，页面上的「选择机器」问的是核心（`GET /api/machines`）。
    let mut _browse = core.state.machines().and_then(|m| {
        agent_core::desktop::browse(&core.state.instance_id(), move |seen| {
            for s in &seen {
                m.lan_found(&s.id, &s.name, &s.host, s.port);
            }
            // 这一轮里没提到的（广播撤了）就别再列了
            let ids: Vec<String> = seen.iter().map(|s| s.id.clone()).collect();
            for p in m.panel() {
                if !ids.contains(&p.id) && !p.paired {
                    m.lan_lost(&p.id);
                }
            }
        })
    });

    let device = core.state.device().map(|d| d.name()).unwrap_or_default();
    println!("  （设备：{device}；Ctrl-C 退出）");
    println!();

    // Ctrl-C **和 SIGTERM** 都要走正常退出路径，让后台任务和资源正常 Drop 清理。
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
    Ok(())
}

/// 这台电脑在局域网里的地址：各个网卡上**私有网段**的 IPv4。
///
/// 不能用「往外连时系统挑哪张网卡」（UDP connect 那个办法）：开着全局代理
/// （Clash 的 TUN 模式之类）的机器上挑中的是虚拟网卡，地址是 198.18.x.x，
/// 手机根本连不到 —— 在这台 Mac 上就是这么打出一个错地址的。所以老实枚举
/// 网卡，只认 192.168/16、10/8、172.16/12。
fn lan_ips() -> Vec<std::net::Ipv4Addr> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs 填链表，用完 freeifaddrs；只读 ifa_addr 指向的 sockaddr_in
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut p = ifap;
        while !p.is_null() {
            let ifa = &*p;
            let up = ifa.ifa_flags & (libc::IFF_UP as u32) != 0;
            if up
                && !ifa.ifa_addr.is_null()
                && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET
            {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if ip.is_private() && !out.contains(&ip) {
                    out.push(ip);
                }
            }
            p = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}
