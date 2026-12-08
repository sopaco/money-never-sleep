//! `mns-butlerd`：管家常驻进程。
//!
//! 为什么要有它：GUI 关掉之后管家本该继续守着——到点提醒、承诺到期、定时
//! 巡检都不该因为「窗口关了」而停。把这个循环留在 GUI 进程里做不到这件事。
//!
//! 它是一个**事件驱动的常驻进程**，不是一个定时器：
//!
//! - 唤醒源——定时巡检、每日巡检、账本事件、自设任务/承诺到期、agent-init
//!   重试；
//! - 循环里没有 tick：它算出「下一次该在什么时候想事情」，然后一直睡到那个
//!   时刻；账本事件与状态变更由 GUI / CLI 通过本地 socket 直接叫醒它；
//! - 没有系统计划任务（launchd / cron / 计划任务）参与：那些每次都要拉起
//!   新进程，还要跟着用户的时钟和休眠漂；这里要的是「同一个进程里的下一次
//!   思考」。
//!
//! 它只做四件事：
//!
//! 1. 按唤醒源跑一次**确定性**判定；
//! 2. 判定要开口时，往 `outbox.jsonl`（审计）与 `pending.jsonl`（投递）各写
//!    一行；
//! 3. 把开口并进会话存档（P4 起本进程是唯一写者），再把投递推给宿主，
//!    由宿主决定要不要弹系统横幅；
//! 4. 确定性内核没有由头时，按需起一次外部 ACP agent，问它有没有一句值得
//!    主动说的话（`agent-init`）。回答必须过通知口径（≤60 字、无买卖话术），
//!    否则本轮沉默；runtime 每轮 `Shutdown`，不留下空闲进程。
//!
//! **它不发系统通知**。macOS 只认 app 的主可执行文件：同 bundle 的守护进程
//! 调 `requestAuthorization` 会拿到 `UNErrorDomain 1`（notificationsNotAllowed）。
//! 判定可以拆进程，送达不行——宿主收到 `DeliverNotice` 后自己发。
//!
//! 它**只读账本**：唤醒时自己用只读连接从数据库提取账户事实
//! （`orchestrator::ledger_facts`），不再依赖 GUI 写出的 `facts.json`——
//! GUI 多久没开都不影响判定。只读边界钉在连接标志上：本进程对账本没有
//! 写路径。
//!
//! 会话存档（`conversation.json`）P4 起只有本进程一个写者（`butler::chat`）：
//! 管家窗口降级为投影，挂上拿快照、断开即 detach，窗口关掉不丢回合——
//! 回答照常收完落盘，重连拿全量快照。ACP 会话的 runtime 也归本进程，
//! 退出时随本进程一起收掉。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Local};
use money_never_sleep::agent::{
    AgentCommand, AgentEvent, AgentHandle, EntryKind, GoalSource, routine,
};
use money_never_sleep::butler::agenda;
use money_never_sleep::butler::chat::{self, ChatEffect, ChatReference};
use money_never_sleep::butler::orchestrator::{
    self, AccountFacts, AgentInitOutcome, AgentInitRecord, Notice, agent_init_backoff,
    append_init_record,
};
use money_never_sleep::butler::radar;
use money_never_sleep::butler::review::{self, ReviewRef, ReviewReport};
use money_never_sleep::butler::schedule;
use money_never_sleep::butler::talk;
use money_never_sleep::butler::{
    Butler, Session, SilentBecause, SpeakCandidate, SpeakDecision, SpeakReason, WakeSource,
    WakeVerdict, writer_lock,
};
use money_never_sleep::ipc::{self, Client, Listener, Signal};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// 单次睡眠的上限。
///
/// 定时器基于单调时钟，而系统休眠时它不前进——睡 6 小时被睡眠打断，醒来时
/// 真实时间可能已经过去一整晚。每半小时用真实时间重算一次，比相信一个跨
/// 睡眠的绝对时刻更稳。它不代表「每半小时巡检一次」：巡检间隔仍由
/// `WakeScheduler` 判定。
const MAX_SLEEP: Duration = Duration::from_secs(30 * 60);

/// 一次 agent-init 的硬超时。超时即本轮沉默——主动开口没有模板兜底，
/// 不说比说一半好，更不能卡住主循环。
const AGENT_INIT_TIMEOUT: Duration = Duration::from_secs(120);

/// 一次每日巡检的硬超时。它比闲聊长：先刷价（网络），再跑一轮只看不写的
/// 复盘。实测一轮手动巡检约 4 分钟，300 秒会卡在正常回合的尾巴上——超时
/// 后按失败记一次，当天按 30 分钟退避重试，最多三次。
const REVIEW_TIMEOUT: Duration = Duration::from_secs(600);

/// `mns today --quiet` 自己的超时。网络卡住时不能把 10 分钟全耗在第一步。
const REVIEW_CLI_TIMEOUT: Duration = Duration::from_secs(180);

/// 用户刚说完话后多久内不自己起话头，以及管家刚提醒过后多久内不重复开口。
///
/// 频率本身已经由设置页的「每天/每周最多」与静音时段把关，这里只回答
/// 「现在插话会不会打断用户 / 重复刚才的话」，所以窗口很短：用户刚聊完
/// 2 小时内不插话，自己刚提醒过 1 小时内不重复。真正的最小节奏是
/// `last_agent_init` 的 1 小时冷却——若这里也取几小时，设置页放宽的额度
/// 会被内部窗口悄悄吃掉。
const AGENT_INIT_CHAT_QUIET_HOURS: i64 = 2;
const AGENT_INIT_SPEAK_QUIET_HOURS: i64 = 1;

/// 账户状态没变时，agent 主动开口的最短间隔（天）。
///
/// 「没变」= 总资产相对变动 <0.5% 且没有腿跨出带宽。状态下不变时每天换
/// 一句话提醒同一件事只是噪音；账户真的变了（金额或跨带）不受这条限制。
const AGENT_INIT_SAME_STATE_DAYS: i64 = 3;

/// 一句提问最多引用几份巡检报告，以及每份塞进上下文的上限。
const MAX_REFERENCES: usize = 3;
const MAX_REFERENCE_CHARS: usize = 6_000;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("mns-butlerd: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    // 监听在前：已有守护进程在跑时直接退出，不做第二个。
    let (listener, mut events) = match ipc::listen("mns-butlerd") {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("mns-butlerd: {error}（已有守护进程在运行）");
            return Ok(());
        }
    };

    let mut link = GuiLink::default();
    link.ensure();

    // agent-init 跑在独立任务里：`start_runtime` 自己起线程，等待回答的
    // 120 秒不能占住这条 select 循环，否则托盘停止与账本唤醒都要排队。
    // 任务完成后只回一条「去排空 pending」，连接仍归主线程独有。
    let (init_tx, mut init_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let init_busy = Arc::new(AtomicBool::new(false));

    // 每日巡检与 agent-init 分开：巡检要刷价 + 跑一轮只读复盘，最长 5 分钟。
    // 结果回主线程再并进会话、保存报告、投递通知。
    let (review_tx, mut review_rx) = tokio::sync::mpsc::unbounded_channel::<ReviewOutcome>();
    let review_busy = Arc::new(AtomicBool::new(false));

    // 市场雷达：抓取 + 打分在独立任务里跑（网络可能几十秒），结果回主线程
    // 再走同一本 ledger 与频控。它不碰账本，因此不需要阻塞线程池。
    let (radar_tx, mut radar_rx) = tokio::sync::mpsc::unbounded_channel::<RadarOutcome>();
    let radar_busy = Arc::new(AtomicBool::new(false));

    // 三条后台任务的句柄打一包，主循环与它调用的两个函数共用同一份引用。
    let background = Background {
        init_busy: &init_busy,
        init_tx: &init_tx,
        review_busy: &review_busy,
        review_tx: &review_tx,
        radar_busy: &radar_busy,
        radar_tx: &radar_tx,
    };

    // P4：管家会话归本进程。窗口只是投影——挂上拿快照、断开即 detach，
    // 广播没人收就丢弃，回合照常收完落盘。
    let mut chat = ChatState::new(listener);
    // 会话用的 ACP runtime 与 agent-init 的各自独立：同一个 `start_runtime`
    // 起的两套线程，互不共用会话。会话这套活到进程退出，由 `finish` 收掉。
    let (agent_handle, mut agent_events) = money_never_sleep::agent::start_runtime();
    let (timeout_tx, mut timeout_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    let runtime = ChatRuntime {
        agent: agent_handle,
        timeouts: timeout_tx,
    };

    // 启动排空：宿主可能整晚没开，攒下的开口此刻并进会话并试着投递。
    // 投不出去的进 backlog，等宿主上线或 30 秒一轮重试。
    chat.drain_pending(&mut link, &runtime).await;

    loop {
        let now = Local::now();
        // 巡检时刻来自设置；`last-review` 只回答「今天跑过没有」。两者都是
        // 小文件读取，与下面 `Butler::load()` 同量级。
        let settings = money_never_sleep::agent::load_settings();
        let last = review::read_last();
        let attempt = review::read_attempt();
        let review = review::schedule(
            now,
            settings.daily_review,
            &settings.daily_review_time,
            last.as_deref(),
            attempt.as_ref(),
        );
        let agenda = match Butler::load() {
            Ok(butler) => {
                let radar = radar::next_fetch(now, &radar::RadarConfig::load());
                agenda::next_with_radar(now, &butler, review.as_ref(), radar)
            }
            Err(error) => {
                eprintln!("mns-butlerd: 管家状态读取失败：{error:#}");
                None
            }
        };
        let (wait, due) = match agenda {
            Some(agenda) => (until(now, agenda.at), Some(agenda)),
            // 状态都读不出来时别空转：等下一次状态变更事件，或半小时后再试。
            None => (MAX_SLEEP, None),
        };

        tokio::select! {
            biased;
            // 状态变更优先：GUI 记完账、CLI 加完任务，都不该等下一次排程。
            event = events.recv() => {
                // 事件源全没了：accept 线程与所有读连接线程都已退出，本地
                // 通道从此无人能连上。继续待着只会变成「活着但聋」的进程
                // ——GUI 下次启动探活失败会再拉一个新的，进程就攒起来。主动
                // 退出：连接断开后 GUI 会收回巡检与通知。
                let Some(event) = event else {
                    link.send(&Signal::Bye);
                    finish(&mut chat, &runtime, agent_events).await;
                    return Ok(());
                };
                if handle_event(event, &mut chat, &mut link, &runtime, &background).await {
                    finish(&mut chat, &runtime, agent_events).await;
                    return Ok(());
                }
            }
            // 会话的超时回调：定时器到点回一个回合序号，对不上就是空转。
            Some(turn) = timeout_rx.recv() => {
                let effects = chat.service.on_timeout(turn);
                chat.apply(effects, &runtime);
            }
            // 会话的 ACP 事件：正文增量、回合结束、失败、授权请求。
            event = agent_events.recv() => {
                let effects = match event {
                    Some(event) => chat.service.on_agent_event(event),
                    // runtime 线程意外退出（正常退出只会发生在 finish 之后）：
                    // 把在飞的一轮按失败收尾，别让等待挂到天荒地老。
                    None => chat.service.on_agent_event(AgentEvent::Failed {
                        message: "agent runtime 已退出".to_owned(),
                    }),
                };
                chat.apply(effects, &runtime);
            }
            // agent-init 已经写好 pending：并进会话并投递。
            Some(()) = init_rx.recv() => {
                chat.drain_pending(&mut link, &runtime).await;
            }
            // 每日巡检跑完：保存报告、并进会话、投递一条安全口径的通知。
            Some(outcome) = review_rx.recv() => {
                deliver_review(outcome, &mut chat, &mut link, &runtime).await;
            }
            // 雷达抓取完：打分、判定、投递。抓取失败也要清 `busy`，否则
            // 一次网络故障会把雷达永久卡住。
            Some(outcome) = radar_rx.recv() => {
                deliver_radar(outcome, &mut chat, &mut link, &runtime).await;
            }
            _ = shutdown_requested() => {
                // 主动告别：GUI 立刻知道判定权回到自己手里，不用等连接 EOF。
                link.send(&Signal::Bye);
                finish(&mut chat, &runtime, agent_events).await;
                return Ok(());
            }
            // 投递积压的重试节拍：没有这条分支，宿主一直不在线时 backlog
            // 要等到下一次事件才有机会出去。sleep 在每次循环重建，事件频繁
            // 时会被重置——没关系，那些路径各自都会顺手排一次积压。
            _ = tokio::time::sleep(Duration::from_secs(30)), if !link.backlog.is_empty() => {
                chat.drain_pending(&mut link, &runtime).await;
            }
            _ = tokio::time::sleep(wait) => {
                // 睡眠被 MAX_SLEEP 截断时还没到点：只重算，不判定。否则一条
                // 三小时后的任务会在第一次截断时就被当成「到点」说出去。
                if let Some(due) = due
                    && Local::now() >= due.at
                {
                    wake(&mut chat, &mut link, &runtime, due.source, &background).await;
                }
            }
        }
    }
}

/// 到目标时刻还差多久。已经过点了就是 0——立刻醒，别等下一个整点。
fn until(now: DateTime<Local>, at: DateTime<Local>) -> Duration {
    let wait = at.signed_duration_since(now);
    if wait <= chrono::Duration::zero() {
        return Duration::ZERO;
    }
    // chrono 的毫秒数转 Duration：不经过浮点，避免极端值溢出。
    Duration::from_millis(wait.num_milliseconds().min(MAX_SLEEP.as_millis() as i64) as u64)
}

/// 三条后台任务（agent-init / 每日巡检 / 市场雷达）的句柄。
///
/// 每个任务都只有两样东西：一个「正在跑」标志，和一个结果回传通道。它们
/// 总是成组出现，打包只是让 [`handle_event`] 与 [`wake`] 不必背十个参数；
/// 行为与逐个传引用完全一致。
struct Background<'a> {
    init_busy: &'a Arc<AtomicBool>,
    init_tx: &'a UnboundedSender<()>,
    review_busy: &'a Arc<AtomicBool>,
    review_tx: &'a UnboundedSender<ReviewOutcome>,
    radar_busy: &'a Arc<AtomicBool>,
    radar_tx: &'a UnboundedSender<RadarOutcome>,
}

/// 处理一条事件。返回 `true` 表示该退出（仅 `Shutdown`）。
async fn handle_event(
    event: ipc::Event,
    chat: &mut ChatState,
    link: &mut GuiLink,
    runtime: &ChatRuntime,
    bg: &Background<'_>,
) -> bool {
    match event {
        ipc::Event::Signal(_, Signal::Wake { ledger }) => {
            let source = match ledger {
                Some(id) => WakeSource::Ledger { id },
                None => WakeSource::Scheduled,
            };
            wake(chat, link, runtime, source, bg).await;
        }
        ipc::Event::Signal(_, Signal::RequestBrief) => {
            // 宿主不在本进程里跑，托盘数字只能问这里要。读快照是阻塞调用，
            // 与唤醒同一处理：放阻塞线程池，别占住 select 循环。
            let brief = match tokio::task::spawn_blocking(|| {
                match money_never_sleep::app::load_snapshot_read_only() {
                    Ok(snapshot) => {
                        let health = orchestrator::record_health(true, None);
                        let mut brief =
                            money_never_sleep::brief::BriefData::from_snapshot(&snapshot);
                        brief.health = Some(health);
                        brief
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        let health = orchestrator::record_health(false, Some(message.clone()));
                        let mut brief = money_never_sleep::brief::BriefData::from_error(message);
                        brief.health = Some(health);
                        brief
                    }
                }
            })
            .await
            {
                Ok(brief) => brief,
                Err(error) => money_never_sleep::brief::BriefData::from_error(format!(
                    "简报计算任务失败：{error}"
                )),
            };
            if let Ok(json) = serde_json::to_string(&brief) {
                link.send(&Signal::Brief { json });
            }
            // 宿主刚跟我们说过话：顺手排一次投递积压。
            chat.drain_pending(link, runtime).await;
        }
        ipc::Event::Signal(_, Signal::NoticeDelivered { notice_id }) => {
            // 宿主确认处理过这条开口，才允许推进 pending 偏移。收不到回执
            // 的条目留在 backlog 里，下一轮重投（幂等，不会重复弹）。
            let before = link.backlog.len();
            link.backlog.retain(|notice| notice.notice_id != notice_id);
            if link.backlog.len() != before && link.backlog.is_empty() {
                if let Some(offset) = link.backlog_offset.take() {
                    orchestrator::write_pending_offset(offset);
                }
            }
        }
        ipc::Event::Signal(_, Signal::SetProactive { enabled }) => {
            if let Err(error) = set_proactive(enabled) {
                eprintln!("mns-butlerd: 保存主动开口开关失败：{error:#}");
            }
        }
        // 窗口挂载：记下连接，回一帧全量快照。挂载不代表回合清零——窗口
        // 断开期间回答照常累积在会话里，快照一帧带全。
        ipc::Event::Signal(conn, Signal::ChatAttach) => {
            chat.conn = Some(conn);
            let effects = chat.service.attach();
            chat.apply(vec![effects], runtime);
            chat.drain_pending(link, runtime).await;
        }
        // 用户发话：账户事实是整段阻塞调用（只读连接全库读取），放阻塞
        // 线程池算完再进会话服务。引用的巡检报告同样在阻塞线程池里读，
        // 正文最多 3 × 6,000 字。
        ipc::Event::Signal(_, Signal::ChatSend { text, attachments }) => {
            let references = if attachments.is_empty() {
                Vec::new()
            } else {
                match tokio::task::spawn_blocking(move || load_references(&attachments)).await {
                    Ok(references) => references,
                    Err(error) => {
                        eprintln!("mns-butlerd: 巡检引用读取任务失败：{error}");
                        Vec::new()
                    }
                }
            };
            let facts = match tokio::task::spawn_blocking(move || chat::current_facts(Local::now()))
                .await
            {
                Ok(facts) => facts,
                Err(error) => {
                    eprintln!("mns-butlerd: 会话事实计算任务失败：{error}");
                    AccountFacts::default()
                }
            };
            let effects = chat.service.send_with_context(text, &facts, &references);
            chat.apply(effects, runtime);
        }
        ipc::Event::Signal(_, Signal::ChatClear) => {
            let effects = chat.service.clear();
            chat.apply(effects, runtime);
        }
        ipc::Event::Signal(_, Signal::ChatSeen) => {
            let effects = chat.service.seen();
            chat.apply(effects, runtime);
        }
        // GUI 重连时也会发 Hello：重新对上连接，别让 GUI 以为没人在。
        ipc::Event::Signal(_, Signal::Hello { .. }) => link.ensure(),
        // 托盘「停止管家进程」。GUI 之后会收到断开并收回巡检与通知。
        ipc::Event::Signal(_, Signal::Shutdown) => return true,
        ipc::Event::Signal(_, Signal::Bye) => {}
        // 窗口断开就是 detach：没有告别帧。等待中的一轮继续跑，广播
        // 从此丢弃，落盘不受影响。
        ipc::Event::Disconnected(id) => {
            if chat.conn == Some(id) {
                chat.conn = None;
            }
        }
        ipc::Event::Signal(_, _) | ipc::Event::Connected(_) => {}
    }
    false
}

async fn wake(
    chat: &mut ChatState,
    link: &mut GuiLink,
    runtime: &ChatRuntime,
    source: WakeSource,
    bg: &Background<'_>,
) {
    // 每次唤醒先做一次内存级过期检查：不产生通知，只把到期 24h 未处理的
    // 任务归档，保证「巡检当天」能看到并只看到一次。文件 IO + flock 放
    // 阻塞线程池，不占 select 循环。
    if let Err(error) =
        tokio::task::spawn_blocking(|| orchestrator::expire_tasks(Local::now())).await
    {
        eprintln!("mns-butlerd: 过期任务检查任务失败：{error}");
    }

    // 每日巡检不是「确定性判定」：它要主动跑一遍复盘，有自己的结果投递。
    // 拦住它，别让下面的内核把「今天是巡检日」误当成一句可说的话。
    if let WakeSource::DailyReview { id } = &source {
        let date = id.strip_prefix("review:").unwrap_or_default().to_owned();
        if !date.is_empty() {
            spawn_daily_review(date, bg.review_busy, bg.review_tx);
        }
        return;
    }
    // 市场雷达同理：它先抓网、再打分，判定在结果回来之后做（同一本
    // ledger、同一套静音与额度），这里只负责起任务。
    if let WakeSource::MarketRadar { .. } = &source {
        spawn_radar(bg.radar_busy, bg.radar_tx);
        return;
    }
    // GUI 可能在我们上次发送之后重启过：先确认连接，既是重连也是 Hello。
    link.ensure();
    let now = Local::now();

    // 账本快照是整段阻塞调用（只读连接全库读取 + 指标计算）。本进程跑在
    // current_thread runtime 上：直接调用会占住 select 循环，巡检期间到达
    // 的停止与账本唤醒都得排队。放阻塞线程池读，读完回主线判定。
    let (ledger, ledger_error) =
        match tokio::task::spawn_blocking(move || orchestrator::ledger_facts_report(now)).await {
            Ok((facts, error)) => (facts, error),
            Err(error) => {
                eprintln!("mns-butlerd: 账户事实计算任务失败：{error}");
                (
                    AccountFacts::default(),
                    Some(format!("账户事实计算任务失败：{error}")),
                )
            }
        };
    // 成败都落一次：失败让托盘亮红灯，成功把旧错误清掉。
    orchestrator::record_health(ledger_error.is_none(), ledger_error);

    // 读-改-写全程持锁：GUI 巡检与 CLI 可能同时各跑一份判定，后保存的
    // 会把先保存的去重键覆盖回旧值。
    let _guard = writer_lock();
    let mut butler = match Butler::load() {
        Ok(butler) => butler,
        Err(error) => {
            eprintln!("mns-butlerd: 管家状态读取失败：{error:#}");
            return;
        }
    };
    // 承诺来自记忆文件（不是账本），在锁内与判定合并：同一份 butler 状态，
    // 「明天到期的承诺」不需要 GUI 那天恰好打开过。
    let facts = ledger.with_promises(&butler.memory, now.date_naive());

    let report = butler.wake(&source, now, &facts);
    if report.wake != WakeVerdict::Wake {
        return;
    }
    if let Err(error) = butler.save() {
        eprintln!("mns-butlerd: 管家状态保存失败：{error:#}");
    }

    match report.speak {
        Some(SpeakDecision::Speak(candidate)) => {
            // 审计队列与投递队列各一行：前者只追加，后者由本进程按偏移消费。
            if let Err(error) = orchestrator::enqueue_notice(now, &candidate) {
                eprintln!("mns-butlerd: 出站队列写入失败：{error:#}");
            }
            if let Err(error) = orchestrator::enqueue_pending(now, &candidate) {
                eprintln!("mns-butlerd: 待投递队列写入失败：{error:#}");
            }

            // 并进会话（本进程是唯一写者）再投给宿主；宿主不在就进积压。
            chat.drain_pending(link, runtime).await;
        }
        // 确定性内核没有由头时，才让 agent 自己找话头。只认定时巡检与
        // agent-init 的尝试节拍/失败重试：「刚记完一笔账」是账本事件，
        // 不该变成一次闲聊。
        Some(SpeakDecision::Silent(silent))
            if silent == SilentBecause::NothingToSay
                && matches!(
                    source,
                    WakeSource::Scheduled | WakeSource::AgentInitRetry { .. }
                )
                && schedule::gate(&butler.state.policy, &butler.state.ledger, now).is_ok() =>
        {
            spawn_agent_init(bg.init_busy, bg.init_tx);
        }
        _ => {}
    }
}

/// 起一次 agent-init。`busy` 保证同一时刻最多一个：主动开口没有排队语义，
/// 上一轮还没答完就再起一轮，只会让两句话互相打架。
fn spawn_agent_init(busy: &Arc<AtomicBool>, done: &UnboundedSender<()>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let busy = busy.clone();
    let done = done.clone();
    tokio::spawn(async move {
        let spoke = match run_agent_init().await {
            Ok(spoke) => spoke,
            Err(error) => {
                eprintln!("mns-butlerd: agent 主动开口失败：{error:#}");
                false
            }
        };
        busy.store(false, Ordering::SeqCst);
        if spoke {
            let _ = done.send(());
        }
    });
}

/// 一轮巡检的结果。失败也要回主线程：用户有权知道今天没跑成。
struct ReviewOutcome {
    date: String,
    result: Result<ReviewReport, String>,
}

/// 一轮雷达抓取的结果。抓取本身失败不是错误：没有新事件就该沉默。
struct RadarOutcome {
    report: radar::RefreshReport,
}

/// 起一次雷达抓取。`busy` 保证同一时刻最多一轮：网络慢时不该叠第二条
/// 抓取任务，也不该让 agenda 反复触发。
fn spawn_radar(busy: &Arc<AtomicBool>, done: &UnboundedSender<RadarOutcome>) {
    // 关掉雷达后，agenda 可能还留着一条已经排好的雷达票（用户就在那一刻
    // 点的开关）。先看配置再起任务：关闭状态下不该再抓一轮，也不该写文件。
    let config = radar::RadarConfig::load();
    if !config.enabled {
        return;
    }
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let busy = busy.clone();
    let done = done.clone();
    tokio::spawn(async move {
        let now = Local::now();
        // 先落一个「已尝试」占位：抓取最多几十秒，这段时间里 agenda 若仍按
        // 「从没抓过」算，会在同一秒内反复排出一张立刻该抓的票，把主循环
        // 打成忙等。抓完再用真实结果覆盖。
        radar::record_attempt(now, false);
        let report = radar::refresh(now, &config).await;
        busy.store(false, Ordering::SeqCst);
        let _ = done.send(RadarOutcome { report });
    });
}

/// 起一次每日巡检。`busy` 保证同一时刻最多一轮：巡检要跑几分钟，
/// 期间每半小时的 agenda 重算不该再叠一轮。
fn spawn_daily_review(date: String, busy: &Arc<AtomicBool>, done: &UnboundedSender<ReviewOutcome>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    // `last-review` 只在成功时写：失败要留给当天的退避重试，不能一失败就
    // 把这一天作废。重试节奏由 `ReviewAttempt` 落盘，进程重启也不会立刻
    // 再拉起一轮。
    let busy = busy.clone();
    let done = done.clone();
    tokio::spawn(async move {
        let result = run_daily_review(&date).await;
        busy.store(false, Ordering::SeqCst);
        let _ = done.send(ReviewOutcome { date, result });
    });
}

/// 刷价 + 一轮只读复盘。
///
/// 与 GUI 手动巡检同一条流水线：`mns today --quiet` 刷新数据并由 CLI 自己
/// 写报告，然后让 ACP agent 按 `routine::daily_review_prompt` 复盘。两处区别：
///
/// - 授权：无人值守，所有权限请求一律拒绝；
/// - prompt 不提供 CLI 入口：`guard_writes` 下 `Execute` 需要确认，而这里
///   没人能确认。给了命令只会让模型反复尝试并被拒，最后卡到超时。报告本身
///   就是这次判断的唯一数据来源。
async fn run_daily_review(date: &str) -> Result<ReviewReport, String> {
    let cli = money_never_sleep::agent::mns_bin().ok_or_else(|| "找不到 mns CLI".to_owned())?;
    let task = tokio::task::spawn_blocking(move || run_today_cli(&cli));
    let today_report = tokio::time::timeout(REVIEW_CLI_TIMEOUT, task)
        .await
        .map_err(|_| format!("mns today 超过 {} 秒没结束", REVIEW_CLI_TIMEOUT.as_secs()))?
        .map_err(|error| format!("巡检 CLI 任务失败：{error}"))??;

    let weekday = review::weekday_text(date);
    // 巡检前顺手抓一次外部环境：失败不阻断巡检，环境块会写「今日未取到」。
    let radar_config = radar::RadarConfig::load();
    let _ = tokio::time::timeout(
        Duration::from_secs(45),
        radar::refresh(Local::now(), &radar_config),
    )
    .await;
    let env = radar::environment_block(radar::MAX_BRIEF_ITEMS);
    let goal =
        routine::daily_review_prompt_with_env(date, &weekday, &today_report, None, env.as_deref());

    let (handle, mut events) = money_never_sleep::agent::start_runtime();
    if handle
        .send(AgentCommand::Start {
            goal,
            settings: review_settings(),
            source: GoalSource::DailyReview,
        })
        .is_err()
    {
        let _ = handle.send(AgentCommand::Shutdown);
        return Err("巡检 agent 会话没能启动".to_owned());
    }
    let raw = collect_message(&handle, &mut events, REVIEW_TIMEOUT).await;
    // 每轮收掉 runtime：butlerd 是长寿进程，别攒空闲 ACP 线程。
    let _ = handle.send(AgentCommand::Shutdown);

    let raw = raw.ok_or_else(|| {
        format!(
            "巡检 agent {} 秒内没答完或会话中断",
            REVIEW_TIMEOUT.as_secs()
        )
    })?;
    // 先取结构化结论，再清洗正文：`validate_talk` 会把围栏剥掉。
    let decision = money_never_sleep::agent::extract_decision(&raw);
    let cleaned = talk::validate_review(&raw).map_err(|error| format!("回答没过校验：{error}"))?;
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() || cleaned == "无" || cleaned == "无。" {
        return Err("巡检没有给出结论".to_owned());
    }

    let mut report = ReviewReport::new("每日巡检", date);
    report.finish("finished", cleaned, decision.map(|decision| decision.raw));
    if let Err(error) = review::save(&report) {
        eprintln!("mns-butlerd: 巡检报告保存失败：{error}");
    }
    // 完整跑完一轮才记账：中途失败的时间留给当天的退避重试，别把一天作废。
    if let Err(error) = review::write_last(date) {
        eprintln!("mns-butlerd: 写入 last-review 失败：{error}");
    }
    review::clear_attempt();
    Ok(report)
}

/// 同步跑 `mns today --quiet`。CLI 自己负责刷新数据与落盘报告，我们只关心
/// 它的输出（给 agent 当事实底稿）与退出码。
fn run_today_cli(cli: &std::path::Path) -> Result<String, String> {
    let mut command = std::process::Command::new(cli);
    command
        .args(["today", "--quiet"])
        .current_dir(money_never_sleep::config::app_data_dir());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .output()
        .map_err(|error| format!("mns today 启动失败：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("mns today 退出码 {:?}", output.status.code())
        } else {
            stderr.to_owned()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if stdout.is_empty() {
        return Err("mns today 没有输出报告".to_owned());
    }
    Ok(stdout)
}

/// 巡检用的 agent 设置。工作目录为空时落到 `agent/workspace`：Finder 拉起
/// 的进程 cwd 是 `/`（macOS 上只读），不能让工具往那里写。
fn review_settings() -> money_never_sleep::agent::AgentSettings {
    let mut settings = money_never_sleep::agent::load_settings();
    if settings.working_dir.trim().is_empty() {
        let dir = money_never_sleep::config::app_data_dir()
            .join("agent")
            .join("workspace");
        let _ = std::fs::create_dir_all(&dir);
        settings.working_dir = dir.to_string_lossy().into_owned();
    }
    settings
}

/// 把窗口传来的引用解析成正文。报告已被删除、还在运行或正文为空就跳过；
/// 最多 3 份，每份截断到 6,000 字，避免一条消息把 ACP 会话撑爆。
fn load_references(attachments: &[ReviewRef]) -> Vec<ChatReference> {
    let mut out = Vec::new();
    for item in attachments.iter().take(MAX_REFERENCES) {
        let Ok(report) = review::load(&item.id) else {
            continue;
        };
        // 与 `@` 选择器同一条规则：只有跑完的报告能被引用。
        if !report.is_quotable() {
            continue;
        }
        let body = report.body.trim();
        let title = if report.title.trim().is_empty() {
            item.title.clone()
        } else {
            report.title.clone()
        };
        out.push(ChatReference {
            title,
            body: clip_text(body, MAX_REFERENCE_CHARS),
            concluded: report.concluded(),
        });
    }
    out
}

fn clip_text(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push_str("\n…（报告过长，已截断）");
    }
    out
}

/// 巡检结果落地：保存报告（成功时）、并进会话、投递一条通知、记频控账。
async fn deliver_review(
    outcome: ReviewOutcome,
    chat: &mut ChatState,
    link: &mut GuiLink,
    runtime: &ChatRuntime,
) {
    let now = Local::now();
    let trigger = format!("review:{}", outcome.date);
    let notice_id = orchestrator::notice_id_for(now, &trigger);
    match outcome.result {
        Ok(report) => {
            let effects =
                chat.service
                    .push_butler(now, report.body.clone(), trigger.clone(), notice_id);
            chat.apply(effects, runtime);

            // banner 用固定安全口径：不引用模型结论，避免买卖点禁词与
            // 60 字限制；完整结论在管家会话里。
            let candidate = SpeakCandidate {
                reason: SpeakReason::DailyReview,
                trigger,
                draft: "今日巡检已完成，点开管家窗口看结论。".to_owned(),
                chat: None,
            };
            if let Err(error) = orchestrator::enqueue_notice(now, &candidate) {
                eprintln!("mns-butlerd: 巡检通知写入失败：{error:#}");
            }
            if let Err(error) = orchestrator::enqueue_pending(now, &candidate) {
                eprintln!("mns-butlerd: 巡检待投递写入失败：{error:#}");
            }
            // 与其它开口同一本账：审计与托盘频控都看得到这次巡检。
            {
                let _guard = writer_lock();
                if let Ok(mut butler) = Butler::load() {
                    butler.state.ledger.record(now, &candidate);
                    butler.state.ledger.trim(now, 30);
                    if let Err(error) = butler.save_state() {
                        eprintln!("mns-butlerd: 巡检账本保存失败：{error:#}");
                    }
                }
            }
            chat.drain_pending(link, runtime).await;
        }
        Err(error) => {
            eprintln!("mns-butlerd: 每日巡检失败：{error}");
            let attempt = review::record_attempt_failure(now, &outcome.date);
            let retrying = !attempt.exhausted(&outcome.date);
            // 还有重试机会：会话里说清原因与重试时间；用尽后才落一份
            // `failed` 报告，让巡检页也看得到这一天为什么没有结论。
            if !retrying {
                let mut report = ReviewReport::new("每日巡检", &outcome.date);
                report.finish("failed", format!("今日巡检没跑成：{error}"), None);
                if let Err(error) = review::save(&report) {
                    eprintln!("mns-butlerd: 失败报告保存失败：{error}");
                }
            }
            let note = if retrying {
                format!(
                    "今日巡检没跑成：{error}（{} 分钟后自动重试）",
                    review::REVIEW_RETRY_MINUTES
                )
            } else {
                format!("今日巡检没跑成：{error}（今天不再重试）")
            };
            let effects = chat.service.push_butler(now, note, trigger, notice_id);
            chat.apply(effects, runtime);
        }
    }
}

/// 雷达抓取后的落地：打分审计 → 判定 → 投递。
///
/// 判定仍走 `schedule::decide`（同一本 ledger、同一套静音与额度），只是
/// 市场类由头有独立额度。模型不参与「说不说」，横幅文案由模板生成。
async fn deliver_radar(
    outcome: RadarOutcome,
    chat: &mut ChatState,
    link: &mut GuiLink,
    runtime: &ChatRuntime,
) {
    let now = Local::now();
    let config = radar::RadarConfig::load();
    // 抓取在飞的时候用户关掉了雷达：结果照常丢，但不再写审计、不再开口。
    if !config.enabled {
        return;
    }
    if !outcome.report.errors.is_empty() {
        eprintln!(
            "mns-butlerd: 雷达部分源失败：{}",
            outcome.report.errors.join("；")
        );
    }

    // 审计：每轮只记分数最高的几条，`mns-butler news --why` 可复算。
    let mut top = radar::evaluate(now);
    top.truncate(5);
    for (item, mut score) in top {
        score.tier = radar::tier_for(score.total, &config);
        let label = match score.tier {
            radar::Tier::Alert => "alert",
            radar::Tier::Brief => "brief",
            radar::Tier::None => "silent",
        };
        radar::record_scored(&radar::ScoredEvent {
            at: now,
            item,
            score,
            outcome: label.to_owned(),
            note: String::new(),
        });
    }

    // 只在锁内做「读-判定-记账」，锁不跨 await。
    let mut chosen: Option<SpeakCandidate> = None;
    let mut suppressed: Vec<radar::SuppressedEvent> = Vec::new();
    {
        let _guard = writer_lock();
        let mut butler = match Butler::load() {
            Ok(butler) => butler,
            Err(error) => {
                eprintln!("mns-butlerd: 雷达判定读取管家状态失败：{error:#}");
                return;
            }
        };
        let rows = radar::candidates_with_suppressed(
            now,
            &config,
            &butler.state.policy,
            &butler.state.ledger,
        );
        if rows.candidates.is_empty() && rows.suppressed.is_empty() {
            return;
        }
        match schedule::decide(
            &rows.candidates,
            now,
            &butler.state.policy,
            &butler.state.ledger,
        ) {
            SpeakDecision::Speak(candidate) => {
                butler.state.ledger.record(now, &candidate);
                chosen = Some(candidate);
            }
            SpeakDecision::Silent(reason) => {
                eprintln!("mns-butlerd: 雷达本轮沉默：{}", reason.label());
                // 有候选却被额度/静音/去重拦下：写进审计，不静默丢。
                let cutoff = now - chrono::Duration::hours(radar::MARKET_TOPIC_GAP_HOURS);
                for candidate in &rows.candidates {
                    let key = format!("suppressed:{}", candidate.trigger);
                    if !butler.state.ledger.suppressed_about(&key, cutoff) {
                        butler
                            .state
                            .ledger
                            .record_suppressed(now, &key, candidate.reason);
                        suppressed.push(radar::SuppressedEvent {
                            candidate: candidate.clone(),
                            detail: format!("本轮开口被拦下：{}", reason.label()),
                        });
                    }
                }
            }
        }
        // 同主题去重拦下的第二条事件：也只留一行审计。
        for event in rows.suppressed {
            let key = format!("suppressed:{}", event.candidate.trigger);
            let cutoff = now - chrono::Duration::hours(radar::MARKET_TOPIC_GAP_HOURS);
            if !butler.state.ledger.suppressed_about(&key, cutoff) {
                butler
                    .state
                    .ledger
                    .record_suppressed(now, &key, event.candidate.reason);
                suppressed.push(event);
            }
        }
        butler.state.ledger.trim(now, 30);
        if let Err(error) = butler.save_state() {
            eprintln!("mns-butlerd: 雷达账本保存失败：{error:#}");
        }
    }

    // 抑制也要能从 outbox 里查到：只写审计，不进 pending、不弹通知。
    for event in &suppressed {
        if let Err(error) = orchestrator::enqueue_suppressed(now, &event.candidate, &event.detail) {
            eprintln!("mns-butlerd: 雷达抑制审计写入失败：{error:#}");
        }
    }

    let Some(candidate) = chosen else {
        return;
    };
    if let Err(error) = orchestrator::enqueue_notice(now, &candidate) {
        eprintln!("mns-butlerd: 雷达通知写入失败：{error:#}");
    }
    if let Err(error) = orchestrator::enqueue_pending(now, &candidate) {
        eprintln!("mns-butlerd: 雷达待投递写入失败：{error:#}");
    }
    chat.drain_pending(link, runtime).await;
}

/// 一轮完整的主动开口。
///
/// 成本与风险都写在这里：起一个独立 ACP runtime，120 秒内拿不到回答就放弃；
/// 拿到回答后必须过 `validate_talk` 与通知口径（≤60 字、无买卖话术），
/// 任何一步不过都沉默——主动开口没有模板兜底，不说比说错好。
///
/// 失败不沉默一整天：结果（含失败原因）写进 `initlog.jsonl`，
/// 下一次尝试按 `agent_init_backoff` 退避。模型返回 `[SILENT]` 是合法
/// 回答，不算失败、不缩短节奏。
///
/// 锁只包「读-改-写」，绝不跨 await：等 agent 回答的 120 秒里不挡
/// 别的写者。
async fn run_agent_init() -> Result<bool> {
    let now = Local::now();
    let (butler, session) = {
        let _guard = writer_lock();
        let mut butler = Butler::load()?;
        if schedule::gate(&butler.state.policy, &butler.state.ledger, now).is_err() {
            return Ok(false);
        }
        // 尝试本身也有节奏：模型可能每次都说「无」，不能每轮巡检都拉起一次
        // 外部会话。成功开口另由 ledger 频控约束。
        let session = Session::load().unwrap_or_default();
        if !agent_init_due(&butler, &session, now) {
            return Ok(false);
        }
        butler.state.last_agent_init = Some(now);
        butler.save_state()?;
        (butler, session)
    };

    // 账户事实与判定同源：只读连接算出来（阻塞调用放阻塞线程池，理由同
    // `wake`），承诺在锁外合并——`butler` 是刚从锁内读出的那份。
    let ledger =
        match tokio::task::spawn_blocking(move || orchestrator::ledger_facts_report(now)).await {
            Ok((facts, error)) => {
                orchestrator::record_health(error.is_none(), error);
                facts
            }
            Err(error) => {
                eprintln!("mns-butlerd: 账户事实计算任务失败：{error}");
                orchestrator::record_health(false, Some(format!("账户事实计算任务失败：{error}")));
                AccountFacts::default()
            }
        };
    let facts = ledger.with_promises(&butler.memory, now.date_naive());

    // 账户状态没变时不要每小时换一句话重复提醒：同一状态 3 天内只开口一次。
    // 决策日前一天例外：那天说「明天决策日、当前偏离多少」有信息量，当天
    // 允许一次。检查在拉起 ACP 会话之前判，省掉一整轮模型成本；抑制本身
    // 写进 outbox 审计，不静默丢。快照只在真正开口后更新，所以「账户后来
    // 变了」仍能识别。
    let decision_weekday = money_never_sleep::config::AppConfig::load()
        .ok()
        .map(|config| config.rebalance.decision_weekday);
    let suppressed_candidate = {
        let _guard = writer_lock();
        let mut butler = Butler::load()?;
        let decision_eve = decision_weekday.is_some_and(|weekday| {
            orchestrator::decision_eve_open(weekday, &butler.state.ledger, now)
        });
        let mut candidate = None;
        if !decision_eve
            && let Some(snapshot) = butler.state.last_agent_init_snapshot.clone()
            && orchestrator::agent_init_state_repeat(
                Some(&snapshot),
                &facts,
                now,
                AGENT_INIT_SAME_STATE_DAYS,
            )
        {
            let key = "suppressed:agent-init:state-unchanged";
            // 同样的抑制原因每天只留一行，避免每次唤醒都刷审计。
            if !butler
                .state
                .ledger
                .suppressed_about(key, now - chrono::Duration::hours(24))
            {
                butler
                    .state
                    .ledger
                    .record_suppressed(now, key, schedule::SpeakReason::AgentInit);
                butler.state.ledger.trim(now, 30);
                butler.save_state()?;
                candidate = Some(SpeakCandidate {
                    reason: schedule::SpeakReason::AgentInit,
                    trigger: format!("agent-init:state-unchanged:{}", now.format("%Y-%m-%d")),
                    draft: format!(
                        "账户状态未变（总资产 ¥{:.2}，没有腿跨出带宽），{} 天内已提醒过，本次不重复提醒。",
                        facts.total_assets, AGENT_INIT_SAME_STATE_DAYS
                    ),
                    chat: None,
                });
            }
        }
        candidate
    };
    if let Some(candidate) = suppressed_candidate {
        if let Err(error) = orchestrator::enqueue_suppressed(
            now,
            &candidate,
            "账户状态未变（总资产变动 <0.5% 且无腿跨带），3 天内已提醒过",
        ) {
            eprintln!("mns-butlerd: agent-init 抑制审计写入失败：{error:#}");
        }
        record_init(
            AgentInitOutcome::Silent,
            Some("账户状态未变，3 天内已提醒过，本次不重复开口"),
        );
        return Ok(false);
    }

    let memory = talk::memory_lines(&butler.memory, now.date_naive());
    let recent = talk::recent_lines(&session);
    let settings = chat::chat_settings();
    let goal = init_goal(&settings, &facts, &memory, &recent);

    let (handle, mut events) = money_never_sleep::agent::start_runtime();
    if handle
        .send(AgentCommand::Start {
            goal,
            settings,
            source: GoalSource::Conversation,
        })
        .is_err()
    {
        let _ = handle.send(AgentCommand::Shutdown);
        record_init(AgentInitOutcome::Failed, Some("agent 会话没能启动"));
        return Ok(false);
    }
    let raw = collect_reply(&handle, &mut events).await;
    // 每轮都收掉 runtime：butlerd 是长寿进程，留着一个空闲的 ACP 线程
    // 只会在用户看不见的地方攒出孤儿进程。
    let _ = handle.send(AgentCommand::Shutdown);

    let Some(raw) = raw else {
        record_init(
            AgentInitOutcome::Failed,
            Some(&format!(
                "agent {} 秒内没答完或会话中断",
                AGENT_INIT_TIMEOUT.as_secs()
            )),
        );
        return Ok(false);
    };
    let cleaned = match talk::validate_talk(&raw) {
        Ok(cleaned) => cleaned,
        Err(error) => {
            record_init(
                AgentInitOutcome::Failed,
                Some(&format!("回答没过校验：{error}")),
            );
            return Ok(false);
        }
    };
    // 与模型约定的不回话标记：命中就到此为止——不进会话、不写投递队列、
    // 不弹通知。它和「没答上来」不同，是合法的正常沉默，不计入失败退避。
    if talk::is_silent_reply(&cleaned) {
        record_init(AgentInitOutcome::Silent, Some("模型返回无话说标记"));
        return Ok(false);
    }
    // 一次生成两段：横幅走最严口径（纯文本、≤60 字），会话版可以说人话。
    // 协议没被遵守、或横幅本身过不了通知口径时，整段回退成旧行为（横幅
    // 与会话同文）；旧行为也过不了，就和以前一样沉默。
    let reply = talk::split_init_reply(&cleaned);
    let mut text = talk::notification_text(&reply.banner);
    let mut chat = reply.chat.and_then(|chat| {
        talk::validate_talk(&chat)
            .ok()
            .filter(|chat| !chat.trim().is_empty())
    });
    if let Err(violation) = schedule::validate_notification(&text) {
        let fallback = talk::notification_text(&talk::strip_init_markers(&cleaned));
        if schedule::validate_notification(&fallback).is_err() {
            record_init(
                AgentInitOutcome::Failed,
                Some(&format!("回答没过通知口径：{violation}")),
            );
            return Ok(false);
        }
        text = fallback;
        chat = None;
    }

    // 等待回答期间别的路径可能已经开过口：重新加载后再查一次额度，并把
    // 这一条记进同一本 ledger——频控与审计不分 agent 还是确定性内核。
    {
        let _guard = writer_lock();
        let mut butler = Butler::load()?;
        let now = Local::now();
        if let Err(reason) = schedule::gate(&butler.state.policy, &butler.state.ledger, now) {
            // 回答已经生成，只是额度/静音不放行：留痕，不静默丢。
            let candidate = SpeakCandidate {
                reason: SpeakReason::AgentInit,
                trigger: agent_init_trigger(&butler.state.ledger, now),
                draft: text,
                chat,
            };
            if let Err(error) = orchestrator::enqueue_suppressed(
                now,
                &candidate,
                &format!("回答到达时被拦下：{}", reason.label()),
            ) {
                eprintln!("mns-butlerd: agent-init 抑制审计写入失败：{error:#}");
            }
            record_init(AgentInitOutcome::Silent, Some("回答到达时额度已满"));
            return Ok(false);
        }
        let candidate = SpeakCandidate {
            reason: SpeakReason::AgentInit,
            trigger: agent_init_trigger(&butler.state.ledger, now),
            draft: text,
            chat,
        };
        butler.state.ledger.record(now, &candidate);
        butler.state.ledger.trim(now, 30);
        butler.state.agent_init_failures = 0;
        // 真正开口后才更新状态基线：抑制不该把「上次说过的状态」挪走。
        butler.state.last_agent_init_snapshot =
            Some(orchestrator::AgentInitSnapshot::from_facts(&facts, now));
        butler.save_state()?;
        orchestrator::enqueue_notice(now, &candidate)?;
        orchestrator::enqueue_pending(now, &candidate)?;
    }
    record_init(AgentInitOutcome::Spoke, None);
    Ok(true)
}

/// 落一笔 agent-init 尝试记录，并按结果更新退避计数。
///
/// 决策日志先行（append-only，`mns-butler status` 直接读）；状态更新
/// 拿写锁、失败不重试——计数丢了最多是退避不准，不能反过来阻断主流程。
/// Spoke 路径在 `run_agent_init` 里已把计数清零并保存，这里只补日志。
fn record_init(outcome: AgentInitOutcome, detail: Option<&str>) {
    let record = AgentInitRecord {
        at: Local::now(),
        outcome,
        detail: detail.map(str::to_owned),
    };
    if let Err(error) = append_init_record(&record) {
        eprintln!("mns-butlerd: agent-init 决策日志写入失败：{error:#}");
    }
    if outcome != AgentInitOutcome::Failed {
        return; // 开口与正常沉默：不动退避计数。
    }
    let _guard = writer_lock();
    let Ok(mut butler) = Butler::load() else {
        return;
    };
    butler.state.agent_init_failures = butler.state.agent_init_failures.saturating_add(1);
    if let Err(error) = butler.save_state() {
        eprintln!("mns-butlerd: agent-init 退避计数保存失败：{error:#}");
    }
}

/// 等到这一轮正文结束。超时、进程报错、会话提前关闭都返回 `None`。
async fn collect_reply(
    handle: &AgentHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> Option<String> {
    collect_message(handle, events, AGENT_INIT_TIMEOUT).await
}

/// 收一轮 agent 的正文，直到回合结束或超时。权限请求一律拒绝：butlerd
/// 没有授权界面，也没人在旁边点确认。
async fn collect_message(
    handle: &AgentHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    timeout: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buffer = String::new();
    loop {
        let event = match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) | Err(_) => return None,
        };
        match event {
            AgentEvent::Delta {
                kind: EntryKind::Message,
                text,
            } => buffer.push_str(&text),
            AgentEvent::Permission(prompt) => {
                let _ = handle.send(AgentCommand::Deny { id: prompt.id });
            }
            AgentEvent::TurnFinished { .. } => return Some(buffer),
            AgentEvent::Finished { .. } => {
                return if buffer.is_empty() {
                    None
                } else {
                    Some(buffer)
                };
            }
            AgentEvent::Failed { message } => {
                eprintln!("mns-butlerd: agent 会话报错：{message}");
                return None;
            }
            _ => {}
        }
    }
}

/// 最近有没有「刚发生的往来」。
///
/// 两个窗口分开：用户刚聊完（2 小时）不该被管家插话；管家自己刚提醒过
/// （1 小时）不该马上重复。更长的节奏交给 `last_agent_init` 的 1 小时冷却
/// 和设置页的每日/每周额度；这里取短窗口，是为了不把那些显式设置悄悄
/// 覆盖掉。
fn recent_activity(butler: &Butler, session: &Session, now: DateTime<Local>) -> bool {
    let chat_cutoff = now - chrono::Duration::hours(AGENT_INIT_CHAT_QUIET_HOURS);
    let speak_cutoff = now - chrono::Duration::hours(AGENT_INIT_SPEAK_QUIET_HOURS);
    session
        .messages
        .iter()
        .any(|message| message.at >= chat_cutoff)
        || butler
            .state
            .ledger
            .records
            .iter()
            .any(|record| record.at >= speak_cutoff)
}

/// 此刻该不该尝试 agent-init：距上次尝试 ≥ 退避时长（无失败 = 1 小时；
/// 失败 1/2/≥3 次 = 15 分钟 / 1 小时 / 6 小时），且最近没有刚发生的
/// 往来。两个条件分开看：管家不该在用户刚说完话时自己起话头，也不该在
/// 模型连续失败时反复花一次会话成本。说多少由设置页的额度与静音时段决定，
/// 这里的 1 小时只是尝试节拍的下限。
fn agent_init_due(butler: &Butler, session: &Session, now: DateTime<Local>) -> bool {
    let cooldown = agent_init_backoff(butler.state.agent_init_failures);
    let attempted_recently = butler
        .state
        .last_agent_init
        .is_some_and(|last| now - last < cooldown);
    !attempted_recently && !recent_activity(butler, session, now)
}

/// agent-init 的触发键：`agent-init:<日期>:<当天序号>`。
///
/// 序号让同一天多条记录彼此不同，去重窗口不会误伤；额度由 ledger 的
/// 每日/每周上限约束。
fn agent_init_trigger(ledger: &schedule::SpeakLedger, now: DateTime<Local>) -> String {
    let prefix = format!("agent-init:{}:", now.format("%Y-%m-%d"));
    let seq = ledger
        .records
        .iter()
        .filter(|record| record.trigger.starts_with(&prefix))
        .count()
        + 1;
    format!("{prefix}{seq}")
}

/// 主动开口的首轮 goal。
///
/// `settings.agent_cli` 是运行这次会话的 ACP 程序（opencode），不是数据入口。
/// 曾经把它直接传给 `agent_init_goal`，导致 prompt 里的命令变成
/// `<opencode 路径> portfolio`——数据入口整段失效。管家的命令入口来自
/// `mns` / `mns-butler` 的安装路径（写在 AGENTS.md 与技能里），不是这里。
/// `settings` 保留在签名里，是为了让回归测试证明它被忽略。
fn init_goal(
    settings: &money_never_sleep::agent::AgentSettings,
    facts: &AccountFacts,
    memory: &[String],
    recent: &[String],
) -> String {
    let _ = settings;
    talk::agent_init_goal(facts, memory, recent)
}

fn set_proactive(enabled: bool) -> Result<()> {
    let _guard = writer_lock();
    let mut butler = Butler::load()?;
    if butler.state.policy.enabled == enabled {
        return Ok(());
    }
    butler.state.policy.enabled = enabled;
    // 只写状态文件：这里只动了开关，顺手重写记忆与任务会把另一个进程
    // 刚写进去的条目覆盖回旧值。
    butler.save_state()
}

/// Ctrl-C / SIGTERM。托盘「停止管家进程」走的是 socket 上的 `Shutdown`，
/// 这两条是终端与系统关机时的兜底。
async fn shutdown_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// 会话 ACP runtime 的把手：命令通道 + 超时回调。
///
/// 拆成结构体只是让 `ChatState::apply` 的签名放得下；两个把手同生同灭——
/// daemon 启动时起线程，退出时 `finish` 发 `Shutdown`。
struct ChatRuntime {
    agent: AgentHandle,
    timeouts: UnboundedSender<u64>,
}

/// P4 的管家会话通道：会话服务 + 窗口挂载点。
///
/// 窗口来去只改 `conn`；服务与 runtime 不动——detach 期间回合照常推进、
/// 照常落盘，窗口重连拿全量快照就能追上。
struct ChatState {
    service: chat::ChatService,
    /// 已挂载窗口的连接 id；`None` = 没人看着，广播丢弃，会话照走。
    conn: Option<u64>,
    /// 会话通道的监听端：`send_to` 定向推给挂载的窗口。
    listener: Listener,
}

impl ChatState {
    fn new(listener: Listener) -> Self {
        Self {
            service: chat::ChatService::new(),
            conn: None,
            listener,
        }
    }

    /// 落地一串会话效果：推给挂着的窗口、起超时定时器、命令 runtime。
    /// 没有窗口时 `Broadcast` 丢弃——订阅者数量不参与回合推进。
    fn apply(&mut self, effects: Vec<ChatEffect>, runtime: &ChatRuntime) {
        for effect in effects {
            match effect {
                ChatEffect::Broadcast(signal) => {
                    if let Some(conn) = self.conn {
                        // 出站队列满（慢读者）即拆线：窗口自己重连拿快照，
                        // 不能让一个卡住的窗口拖住会话服务。
                        self.listener.send_to(conn, &signal);
                    }
                }
                ChatEffect::Timeout { turn } => {
                    let timeouts = runtime.timeouts.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(chat::CHAT_TIMEOUT).await;
                        let _ = timeouts.send(turn);
                    });
                }
                ChatEffect::Runtime(command) => {
                    if runtime.agent.send(command).is_err() {
                        // runtime 线程没了：按失败收尾这一轮，别把「正在想」
                        // 挂到天荒地老。收尾只会再产生广播，不会递归。
                        let effects = self.service.on_agent_event(AgentEvent::Failed {
                            message: "agent runtime 已退出".to_owned(),
                        });
                        self.apply(effects, runtime);
                    }
                }
            }
        }
    }

    /// 排空待投递队列：并进会话（按 `notice_id` 幂等），逐条投给宿主，
    /// **全部成功才推进偏移**；投不出去的留在 backlog 等下一轮。
    ///
    /// 顺序不能反：先并进会话再投递的话，宿主崩溃重启也不会丢消息——
    /// 偏移没动，重启后重读重投，会话层有幂等，宿主侧有 delivered 去重。
    async fn drain_pending(&mut self, link: &mut GuiLink, runtime: &ChatRuntime) {
        if link.backlog.is_empty() {
            let offset = orchestrator::read_pending_offset();
            let Ok((new_offset, notices)) = orchestrator::take_pending(offset) else {
                return;
            };
            if notices.is_empty() {
                return;
            }
            link.backlog = notices;
            link.backlog_offset = Some(new_offset);
        }
        let notices = std::mem::take(&mut link.backlog);
        let effects = self.service.merge_notices(&notices, self.conn.is_some());
        self.apply(effects, runtime);

        // 发出后不立刻移出 backlog：等宿主回执 `NoticeDelivered`。回执丢了
        // 下一轮会重投，宿主按 `notices.jsonl` 幂等，最多多一次 IPC 往返。
        let mut kept = Vec::with_capacity(notices.len());
        for notice in notices {
            // 序列化失败（实际上不可能：全是字符串与时间戳）只能跳过，
            // 不能让一条坏数据堵住后面的。
            let Ok(json) = serde_json::to_string(&notice) else {
                continue;
            };
            let _ = link.send(&Signal::DeliverNotice { json });
            kept.push(notice);
        }
        link.backlog = kept;
        if link.backlog.is_empty() {
            if let Some(offset) = link.backlog_offset.take() {
                orchestrator::write_pending_offset(offset);
            }
        }
    }
}

/// 退出收尾：放弃在飞的一轮（不落半截回答），请会话 runtime 自行结束，
/// 限时等它收摊。
///
/// `Shutdown` → runner 命令循环 break → 事件通道关闭（`recv` 得 `None`）→
/// ACP 连接 Drop → 子进程组被 SIGKILL。限时 3 秒：收不掉也不能陪葬，
/// 宿主会在连接断开后收回巡检与通知。
async fn finish(
    chat: &mut ChatState,
    runtime: &ChatRuntime,
    mut agent_events: UnboundedReceiver<AgentEvent>,
) {
    let effects = chat.service.shutdown();
    for effect in effects {
        if let ChatEffect::Runtime(command) = effect {
            let _ = runtime.agent.send(command);
        }
        // Broadcast：都要退了，没有要照顾的订阅者。
    }
    let _ = tokio::time::timeout(Duration::from_secs(3), agent_events.recv()).await;
}

/// 到 GUI 的长连接。
///
/// 「连接活着」本身就是心跳：GUI 关掉时写失败，下一次 `ensure` 重连；守护
/// 进程崩掉时 GUI 侧收到 `Disconnected`。不需要定时 ping，也不需要心跳文件。
#[derive(Default)]
struct GuiLink {
    client: Option<Client>,
    /// 没投出去的 pending 条目：宿主不在线时攒着，30 秒一轮或宿主/窗口
    /// 下次说话时重试。空 = 没有积压。
    backlog: Vec<Notice>,
    /// backlog 对应的 `pending.jsonl` 目标偏移：全部投出去才推进。
    backlog_offset: Option<u64>,
}

impl GuiLink {
    /// 还没有连接时连一次并自我介绍。已有连接则不动——空闲探测留到真正
    /// 需要发送的时候。
    fn ensure(&mut self) {
        if self.client.is_some() {
            return;
        }
        if let Ok(mut client) = ipc::connect("mns-gui")
            && client
                .send(&Signal::Hello {
                    role: "daemon".to_owned(),
                })
                .is_ok()
        {
            self.client = Some(client);
        }
    }

    /// 发一条信号。连接断了就重连一次再发；仍然失败返回 false。
    fn send(&mut self, signal: &Signal) -> bool {
        if let Some(client) = self.client.as_mut()
            && client.send(signal).is_ok()
        {
            return true;
        }
        self.client = None;
        let Ok(mut client) = ipc::connect("mns-gui") else {
            return false;
        };
        let hello = client.send(&Signal::Hello {
            role: "daemon".to_owned(),
        });
        if hello.is_err() || client.send(signal).is_err() {
            return false;
        }
        self.client = Some(client);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use money_never_sleep::butler::Memory;

    fn at(day: u32, hour: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 11, day, hour, 0, 0)
            .single()
            .unwrap()
    }

    fn butler_with(records: Vec<(DateTime<Local>, &str)>) -> Butler {
        let mut butler = Butler {
            state: money_never_sleep::butler::ButlerState::default(),
            memory: Memory::default(),
            tasks: money_never_sleep::butler::TaskBoard::default(),
        };
        for (when, trigger) in records {
            butler.state.ledger.record(
                when,
                &SpeakCandidate {
                    reason: SpeakReason::AgentInit,
                    trigger: trigger.to_owned(),
                    draft: "x".to_owned(),
                    chat: None,
                },
            );
        }
        butler
    }

    #[test]
    fn 刚发生的往来才挡住主动开口() {
        let now = at(16, 10);
        let empty = Butler {
            state: money_never_sleep::butler::ButlerState::default(),
            memory: Memory::default(),
            tasks: money_never_sleep::butler::TaskBoard::default(),
        };
        assert!(!recent_activity(&empty, &Session::default(), now));

        // 管家刚说过话：1 小时内不再自己起话头，哪怕会话文件还没更新。
        let spoke = butler_with(vec![(
            now - chrono::Duration::minutes(1),
            "agent-init:2026-11-16:1",
        )]);
        assert!(recent_activity(&spoke, &Session::default(), now));
        // 70 分钟前说过：1 小时窗口已过。
        let long_ago = butler_with(vec![(
            now - chrono::Duration::minutes(70),
            "agent-init:2026-11-16:1",
        )]);
        assert!(!recent_activity(&long_ago, &Session::default(), now));

        // 用户 1 小时前聊过：2 小时内不插话。
        let mut session = Session::default();
        session
            .messages
            .push(money_never_sleep::butler::Message::user(
                now - chrono::Duration::hours(1),
                "在吗",
            ));
        assert!(recent_activity(&empty, &session, now));
        // 用户 3 小时前聊过：可以开口。
        let mut session = Session::default();
        session
            .messages
            .push(money_never_sleep::butler::Message::user(
                now - chrono::Duration::hours(3),
                "晚安",
            ));
        assert!(!recent_activity(&empty, &session, now));
    }

    #[test]
    fn 尝试主动开口要隔一小时() {
        let now = at(16, 10);
        let mut butler = butler_with(vec![]);
        assert!(agent_init_due(&butler, &Session::default(), now));
        // 上一轮试过、模型回了无话说标记：频率不影响尝试节拍，1 小时内不再试。
        butler.state.last_agent_init = Some(now - chrono::Duration::minutes(30));
        assert!(!agent_init_due(&butler, &Session::default(), now));
        // 过了 1 小时可以再试。
        butler.state.last_agent_init = Some(now - chrono::Duration::minutes(70));
        assert!(agent_init_due(&butler, &Session::default(), now));
    }

    #[test]
    fn 失败后退避而不是沉默一整天() {
        let now = at(16, 10);
        let mut butler = butler_with(vec![]);
        // 1 小时前失败 1 次：15 分钟退避已过，应当再试。
        butler.state.last_agent_init = Some(now - chrono::Duration::hours(1));
        butler.state.agent_init_failures = 1;
        assert!(agent_init_due(&butler, &Session::default(), now));
        // 10 分钟前刚失败：还在 15 分钟退避里，不试。
        butler.state.last_agent_init = Some(now - chrono::Duration::minutes(10));
        butler.state.agent_init_failures = 1;
        assert!(!agent_init_due(&butler, &Session::default(), now));
        // 失败 2 次、20 分钟前：1 小时退避未到。
        butler.state.last_agent_init = Some(now - chrono::Duration::minutes(20));
        butler.state.agent_init_failures = 2;
        assert!(!agent_init_due(&butler, &Session::default(), now));
        // 失败 2 次、70 分钟前：可以再试。
        butler.state.last_agent_init = Some(now - chrono::Duration::minutes(70));
        butler.state.agent_init_failures = 2;
        assert!(agent_init_due(&butler, &Session::default(), now));
        // 退避再短，用户刚聊完天就不主动开口。
        butler.state.last_agent_init = Some(now - chrono::Duration::hours(3));
        butler.state.agent_init_failures = 3;
        let mut session = Session::default();
        session
            .messages
            .push(money_never_sleep::butler::Message::user(
                now - chrono::Duration::minutes(1),
                "刚聊完",
            ));
        assert!(!agent_init_due(&butler, &session, now));
    }

    #[test]
    fn 主动开口不泄露_acp_agent_路径但保留真实工具入口() {
        let settings = money_never_sleep::agent::AgentSettings {
            agent_cli: "/opt/agent/opencode".to_owned(),
            ..Default::default()
        };
        let goal = init_goal(&settings, &AccountFacts::default(), &[], &[]);
        assert!(
            !goal.contains("/opt/agent/opencode"),
            "agent_cli 是 ACP 程序，不能当成数据入口写进 prompt"
        );
        assert!(
            goal.contains("mns-butler task add"),
            "提醒必须走真实的到点任务"
        );
        assert!(!goal.contains("不要执行命令"), "能力优先，不再全禁工具");
    }

    #[test]
    fn 触发键带上当天序号() {
        let now = at(16, 10);
        let empty = butler_with(vec![]);
        assert_eq!(
            agent_init_trigger(&empty.state.ledger, now),
            "agent-init:2026-11-16:1"
        );
        let spoken = butler_with(vec![(at(16, 9), "agent-init:2026-11-16:1")]);
        assert_eq!(
            agent_init_trigger(&spoken.state.ledger, now),
            "agent-init:2026-11-16:2"
        );
    }
}
