//! 市场事件雷达：把「外面发生了什么」变成可审计的开口候选。
//!
//! 这一层只做三件事，全部可离线复算：
//!
//! 1. **抓取**固定几个公开源（Google News RSS + 指数行情），归一化成
//!    [`FeedItem`]；抓不到就是空，不编。
//! 2. **打分**：类别权重、时效、来源层级、行情幅度、去重，得到 [`EventScore`]。
//! 3. **成候选**：达到阈值的转成 [`SpeakCandidate`]，交给守护进程走同一本
//!    ledger / 频控 / 静音。模型只在之后把这些事实说成人话。
//!
//! 为什么「说不说」必须在这一层定：用户问「今天为什么弹了这条」时，答案要能
//! 在无网络、无模型的条件下复算。模型可以决定「怎么说」，不能决定「说不说」。
//!
//! 边界（与 `mns-advisor/references/evidence-boundary.md` 一致）：事件只能用
//! 来解释影响面与执行条件，不能改写目标仓位、不能产生买卖点。横幅文案由
//! [`banner_for`] 确定性生成，模型不参与；会话版由 [`crate::butler::talk`]
//! 在事实块约束下生成。

use std::io::Write;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Timelike};
use serde::{Deserialize, Serialize};

use super::butler_dir;
use super::schedule::{SpeakCandidate, SpeakLedger, SpeakPolicy, SpeakReason};

/// 雷达在一天里的活跃时段（含起点、不含终点）。
pub const RADAR_START_HOUR: u32 = 8;
pub const RADAR_END_HOUR: u32 = 23;
/// 默认抓取间隔（分钟）。2 小时 = 每天约 8 次，足以覆盖盘中与盘后。
pub const DEFAULT_INTERVAL_MINUTES: i64 = 120;
/// 单次刷新每个源最多取几条。
pub const MAX_PER_FEED: usize = 20;
/// 事件库保留上限（按条数；另有 30 天时间窗）。
pub const MAX_ITEMS_KEPT: usize = 2000;
/// 巡检/简报最多带几条进 prompt。
pub const MAX_BRIEF_ITEMS: usize = 6;

/// 一次抓到的原始事件。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeedItem {
    /// url 的 FNV-1a 哈希，稳定去重键。
    pub id: String,
    /// `rate` / `inflation` / `china_policy` / `trade_geo` / `qdii` / `market_move`。
    pub topic: String,
    pub source: String,
    pub title: String,
    pub url: String,
    /// RFC3339（本地时区）。解析失败时用抓取时刻兜底，并在 reason 里标注。
    pub published_at: String,
    #[serde(default)]
    pub summary: String,
}

impl FeedItem {
    pub fn published(&self) -> Option<DateTime<Local>> {
        DateTime::parse_from_rfc3339(&self.published_at)
            .ok()
            .map(|at| at.with_timezone(&Local))
    }
}

/// 一条指数/波动率报价。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quote {
    pub symbol: String,
    pub name: String,
    pub price: f64,
    pub change_pct: f64,
}

/// 抓取时点的行情快照。`as_of` 是抓取时间，不是行情时间。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub as_of: String,
    #[serde(default)]
    pub quotes: Vec<Quote>,
    #[serde(default)]
    pub vix: Option<f64>,
    #[serde(default)]
    pub vix_change_pct: Option<f64>,
}

impl MarketSnapshot {
    pub fn quote(&self, symbol: &str) -> Option<&Quote> {
        self.quotes.iter().find(|quote| quote.symbol == symbol)
    }

    /// 当天最大单日涨跌幅（绝对值），用于「市场异动」打分。
    pub fn max_abs_change(&self) -> f64 {
        self.quotes
            .iter()
            .filter(|quote| quote.symbol != "^VIX")
            .map(|quote| quote.change_pct.abs())
            .fold(0.0, f64::max)
    }
}

/// 事件等级。`None` = 入库但不说话。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Alert,
    Brief,
    None,
}

/// 一次打分。`reasons` 保留每个分项，`mns-butler news --why` 直接展示。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventScore {
    pub total: f64,
    pub category: String,
    pub tier: Tier,
    /// 命中的关键词（事件指纹用）。
    #[serde(default)]
    pub signals: Vec<String>,
    /// 影响腿（`美股` / `A股` / `逆周期`）。
    #[serde(default)]
    pub legs: Vec<String>,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// 落盘的打分记录：说了还是没说、为什么。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScoredEvent {
    pub at: DateTime<Local>,
    pub item: FeedItem,
    pub score: EventScore,
    /// `alert` / `brief` / `silent`。
    pub outcome: String,
    #[serde(default)]
    pub note: String,
}

/// 雷达运行参数。来自 `config.toml [butler]`，每次判定前重新读。
#[derive(Clone, Debug, PartialEq)]
pub struct RadarConfig {
    pub enabled: bool,
    pub interval_minutes: i64,
    /// 简报时刻（当天分钟数，如 08:10 = 490）。
    pub brief_minutes: Vec<u32>,
    pub alert_threshold: f64,
    pub brief_threshold: f64,
    pub max_per_feed: usize,
}

impl Default for RadarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: DEFAULT_INTERVAL_MINUTES,
            brief_minutes: vec![8 * 60 + 10, 20 * 60 + 40],
            alert_threshold: 0.85,
            brief_threshold: 0.60,
            max_per_feed: MAX_PER_FEED,
        }
    }
}

impl RadarConfig {
    /// 从应用配置读取；读不到时用默认值。解析 `"08:10,20:40"`。
    pub fn load() -> Self {
        let mut config = Self::default();
        let Ok(app) = crate::config::AppConfig::load() else {
            return config;
        };
        let butler = &app.butler;
        config.enabled = butler.market_enabled;
        config.interval_minutes = butler.market_interval_minutes.clamp(30, 720);
        config.alert_threshold = butler.market_alert_threshold.clamp(0.3, 1.5);
        config.brief_threshold = butler.market_brief_threshold.clamp(0.2, 1.5);
        if let Some(minutes) = parse_brief_times(&butler.market_brief_times)
            && !minutes.is_empty()
        {
            config.brief_minutes = minutes;
        }
        config
    }
}

/// `"08:10,20:40"` → `[490, 1240]`。非法项跳过；全非法时返回 `None`。
pub fn parse_brief_times(text: &str) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (hour, minute) = part.split_once(':')?;
        let hour: u32 = hour.parse().ok()?;
        let minute: u32 = minute.parse().ok()?;
        if hour < 24 && minute < 60 {
            out.push(hour * 60 + minute);
        }
    }
    out.sort_unstable();
    out.dedup();
    (!out.is_empty()).then_some(out)
}

// ── 路径与存储 ──────────────────────────────────────────────────────────

pub fn store_dir() -> PathBuf {
    butler_dir().join("news")
}

pub fn items_path() -> PathBuf {
    store_dir().join("items.jsonl")
}

pub fn scored_path() -> PathBuf {
    store_dir().join("scored.jsonl")
}

pub fn market_path() -> PathBuf {
    store_dir().join("market.json")
}

pub fn attempt_path() -> PathBuf {
    store_dir().join("attempt.json")
}

/// 上一次抓取的时刻与结果。`None` = 从未抓过。
///
/// 它只约束「多久再抓一次」：抓取成功按配置间隔，失败 20 分钟后重试。
/// 没有它，网络一直不通时 agenda 会每次循环都算出一张「立刻该抓」的票，
/// 把守护进程打成忙等。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RadarAttempt {
    pub at: String,
    #[serde(default)]
    pub ok: bool,
}

pub fn last_attempt() -> Option<(DateTime<Local>, bool)> {
    let text = std::fs::read_to_string(attempt_path()).ok()?;
    let attempt: RadarAttempt = serde_json::from_str(&text).ok()?;
    let at = DateTime::parse_from_rfc3339(&attempt.at)
        .ok()?
        .with_timezone(&Local);
    Some((at, attempt.ok))
}

pub fn record_attempt(now: DateTime<Local>, ok: bool) {
    let _ = std::fs::create_dir_all(store_dir());
    let attempt = RadarAttempt {
        at: now.to_rfc3339(),
        ok,
    };
    if let Ok(body) = serde_json::to_string_pretty(&attempt) {
        let path = attempt_path();
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// 下一次该抓的时刻。`Some(now)` = 已经该抓了（从没抓过，或上次成/败已
/// 超过各自的间隔）；否则交给 [`next_tick`] 算下一个整点。
pub fn next_fetch(now: DateTime<Local>, config: &RadarConfig) -> Option<DateTime<Local>> {
    if !config.enabled {
        return None;
    }
    let interval = Duration::minutes(config.interval_minutes.clamp(30, 720));
    match last_attempt() {
        Some((at, ok)) => {
            let gap = if ok { interval } else { Duration::minutes(20) };
            if now - at >= gap && in_active_window(now) {
                Some(now)
            } else {
                next_tick(now, config)
            }
        }
        None if in_active_window(now) => Some(now),
        None => next_tick(now, config),
    }
}

/// 雷达只在这个时段内抓取：凌晨抓回来的新闻没人看，行情也没开盘。
fn in_active_window(now: DateTime<Local>) -> bool {
    (RADAR_START_HOUR..RADAR_END_HOUR).contains(&now.hour())
}

/// 最近一次行情快照。超过 `max_age_hours` 视为过期，返回 `None`。
pub fn market_snapshot(max_age_hours: i64) -> Option<MarketSnapshot> {
    let text = std::fs::read_to_string(market_path()).ok()?;
    let snapshot: MarketSnapshot = serde_json::from_str(&text).ok()?;
    let at = DateTime::parse_from_rfc3339(&snapshot.as_of)
        .ok()?
        .with_timezone(&Local);
    (Local::now() - at <= Duration::hours(max_age_hours)).then_some(snapshot)
}

/// 事件库（去重后，按发布时间倒序）。
pub fn load_items() -> Vec<FeedItem> {
    let Ok(text) = std::fs::read_to_string(items_path()) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut items: Vec<FeedItem> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<FeedItem>(line).ok())
        .filter(|item| seen.insert(item.id.clone()))
        .collect();
    items.sort_by(|a, b| b.published_at.cmp(&a.published_at));
    items
}

pub fn load_scored(limit: usize) -> Vec<ScoredEvent> {
    let Ok(text) = std::fs::read_to_string(scored_path()) else {
        return Vec::new();
    };
    let mut rows: Vec<ScoredEvent> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<ScoredEvent>(line).ok())
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.at));
    rows.truncate(limit);
    rows
}

fn append_jsonl<T: Serialize>(path: &PathBuf, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")
}

/// 重写事件库：30 天窗口 + 条数上限。失败只影响体积，不影响判定。
fn compact_items(now: DateTime<Local>) {
    let cutoff = now - Duration::days(30);
    let mut items = load_items();
    items.retain(|item| item.published().is_none_or(|at| at >= cutoff));
    items.truncate(MAX_ITEMS_KEPT);
    let mut body = String::new();
    for item in &items {
        if let Ok(line) = serde_json::to_string(item) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    let _ = std::fs::create_dir_all(store_dir());
    let _ = std::fs::write(items_path(), body);
}

// ── 抓取 ────────────────────────────────────────────────────────────────

/// 固定主题。每个主题一个 Google News RSS 查询，中英文关键词都放进去。
pub const FEEDS: &[(&str, &str)] = &[
    (
        "rate",
        "美联储 OR FOMC OR 利率决议 OR 鲍威尔 OR 降息 OR 加息",
    ),
    ("inflation", "美国 CPI OR 非农 OR 失业率 OR PCE OR 通胀"),
    (
        "china_policy",
        "中国央行 OR 降准 OR 降息 OR LPR OR 财政部 OR 国常会",
    ),
    ("trade_geo", "关税 OR 制裁 OR 出口管制 OR 地缘冲突 OR 停火"),
    ("qdii", "QDII 限购 OR 暂停申购 OR 外汇额度 OR 跨境ETF"),
    (
        "market_move",
        "美股 暴跌 OR 熔断 OR 纳指 大跌 OR A股 大跌 OR 恒指 大跌",
    ),
];

fn http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/120.0 Safari/537.36",
        )
        .timeout(std::time::Duration::from_secs(12))
        .build()
}

fn feed_url(query: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse("https://news.google.com/rss/search").ok()?;
    url.query_pairs_mut()
        .append_pair("q", query)
        .append_pair("hl", "zh-CN")
        .append_pair("gl", "CN")
        .append_pair("ceid", "CN:zh-Hans");
    Some(url)
}

/// 一次刷新的结果，供 `mns-butler news --fetch` 与守护进程共用。
#[derive(Clone, Debug, Default)]
pub struct RefreshReport {
    pub fetched: usize,
    pub new_items: usize,
    pub market_ok: bool,
    pub errors: Vec<String>,
}

/// 抓取所有源并落盘。网络失败只记错误，不让整轮失败。
pub async fn refresh(now: DateTime<Local>, config: &RadarConfig) -> RefreshReport {
    let mut report = RefreshReport::default();
    let client = match http_client() {
        Ok(client) => client,
        Err(error) => {
            report.errors.push(format!("HTTP 客户端构建失败：{error}"));
            record_attempt(now, false);
            return report;
        }
    };

    let mut fetched: Vec<FeedItem> = Vec::new();
    for (topic, query) in FEEDS {
        let Some(url) = feed_url(query) else {
            continue;
        };
        match client.get(url).send().await {
            Ok(response) if response.status().is_success() => match response.text().await {
                Ok(body) => {
                    let mut rows = parse_rss(&body, topic, now);
                    rows.truncate(config.max_per_feed.max(1));
                    report.fetched += rows.len();
                    fetched.extend(rows);
                }
                Err(error) => report.errors.push(format!("{topic}: 读取失败 {error}")),
            },
            Ok(response) => report
                .errors
                .push(format!("{topic}: HTTP {}", response.status())),
            Err(error) => report.errors.push(format!("{topic}: {error}")),
        }
    }

    // 指数行情独立抓：新闻源全挂时，至少「市场异动」还能成立。
    match fetch_market(&client, now).await {
        Ok(snapshot) => {
            report.market_ok = true;
            save_market(&snapshot);
        }
        Err(error) => report.errors.push(format!("行情: {error}")),
    }

    let existing: std::collections::HashSet<String> =
        load_items().into_iter().map(|item| item.id).collect();
    let mut added = 0usize;
    for item in fetched {
        if existing.contains(&item.id) {
            continue;
        }
        if append_jsonl(&items_path(), &item).is_ok() {
            added += 1;
        }
    }
    report.new_items = added;
    compact_items(now);
    compact_scored();
    // 只要有一路成功就算这次抓取成功：新闻源偶发超时不该让行情也停摆。
    record_attempt(
        now,
        report.market_ok || report.fetched > 0 || report.new_items > 0,
    );
    report
}

/// 打分日志超过 4,000 行时只留最近 2,000 行。审计要能查，但不需要无限增长。
fn compact_scored() {
    let Ok(text) = std::fs::read_to_string(scored_path()) else {
        return;
    };
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() <= 4000 {
        return;
    }
    let keep = lines[lines.len() - 2000..].join("\n");
    let _ = std::fs::write(scored_path(), format!("{keep}\n"));
}

/// 解析 Google News RSS。字段缺失就跳过；解析错误只影响本条。
pub fn parse_rss(xml: &str, topic: &str, now: DateTime<Local>) -> Vec<FeedItem> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_str(xml);
    // 不裁掉文本里的空白：`&amp;` 会拆成多段 Text/GeneralRef，裁掉边缘空白
    // 会把「英特尔 & AMD」粘成「英特尔AMD」。空白统一在 `finish` 里收。
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut current: Option<RawItem> = None;
    let mut field: Option<&'static str> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(event)) => match event.name().as_ref() {
                b"item" => current = Some(RawItem::default()),
                b"title" => field = Some("title"),
                b"link" => field = Some("link"),
                b"pubDate" => field = Some("pubDate"),
                b"source" => field = Some("source"),
                b"description" => field = Some("description"),
                _ => {}
            },
            Ok(Event::Text(text)) => {
                if let (Some(item), Some(key)) = (current.as_mut(), field)
                    && let Ok(value) = text.decode()
                {
                    item.push(key, &value);
                }
            }
            // quick-xml 0.41 把 `&amp;` / `&#8212;` 这类引用单独发成
            // `GeneralRef`，不再塞回 Text。漏掉它会把「英特尔 & AMD」
            // 读成「英特尔 AMD」，或把转义 HTML 的摘要读成半截属性名。
            Ok(Event::GeneralRef(reference)) => {
                if let (Some(item), Some(key)) = (current.as_mut(), field) {
                    let resolved = match reference.resolve_char_ref() {
                        Ok(Some(ch)) => Some(ch.to_string()),
                        _ => {
                            let name = reference.decode().unwrap_or_default();
                            quick_xml::escape::resolve_predefined_entity(name.trim())
                                .map(str::to_owned)
                        }
                    };
                    if let Some(text) = resolved {
                        item.push(key, &text);
                    }
                }
            }
            Ok(Event::CData(data)) => {
                if let (Some(item), Some(key)) = (current.as_mut(), field) {
                    let value = String::from_utf8_lossy(&data).into_owned();
                    item.push(key, &value);
                }
            }
            Ok(Event::End(event)) => {
                if event.name().as_ref() == b"item"
                    && let Some(raw) = current.take()
                    && let Some(item) = raw.finish(topic, now)
                {
                    items.push(item);
                }
                field = None;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

#[derive(Default)]
struct RawItem {
    title: String,
    link: String,
    pub_date: String,
    source: String,
    description: String,
}

impl RawItem {
    fn push(&mut self, key: &str, value: &str) {
        // 同一字段可能被拆成多段（实体引用、CDATA），按顺序拼接；空值不占位。
        let slot = match key {
            "title" => &mut self.title,
            "link" => &mut self.link,
            "pubDate" => &mut self.pub_date,
            "source" => &mut self.source,
            "description" => &mut self.description,
            _ => return,
        };
        slot.push_str(value);
    }

    fn finish(self, topic: &str, now: DateTime<Local>) -> Option<FeedItem> {
        let title = clean_text(&self.title);
        if title.is_empty() {
            return None;
        }
        let url = self.link.trim().to_owned();
        if url.is_empty() {
            return None;
        }
        // Google News 的标题常以「 - 来源」结尾，来源又单独给了 `<source>`。
        let mut source = clean_text(&self.source);
        let title = match title.rsplit_once(" - ") {
            Some((head, tail)) if source.is_empty() => {
                source = tail.trim().to_owned();
                head.trim().to_owned()
            }
            Some((head, tail)) if tail.trim() == source => head.trim().to_owned(),
            _ => title,
        };
        if source.is_empty() {
            source = "Google News".to_owned();
        }
        let published_at = DateTime::parse_from_rfc2822(self.pub_date.trim())
            .map(|at| at.with_timezone(&Local).to_rfc3339())
            .unwrap_or_else(|_| now.to_rfc3339());
        Some(FeedItem {
            id: format!("{:016x}", fnv1a(url.as_bytes())),
            topic: topic.to_owned(),
            source,
            title,
            url,
            published_at,
            summary: clean_text(&self.description).chars().take(160).collect(),
        })
    }
}

fn clean_text(text: &str) -> String {
    // Google 的 description 里带 HTML；只做最小清理，保留可读文本。
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

fn save_market(snapshot: &MarketSnapshot) {
    if let Some(parent) = market_path().parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(body) = serde_json::to_string_pretty(snapshot) {
        let tmp = market_path().with_extension("json.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, market_path());
        }
    }
}

/// 抓指数：美股/欧洲/日本走 Yahoo chart，A 股/港股走东方财富。
async fn fetch_market(
    client: &reqwest::Client,
    now: DateTime<Local>,
) -> Result<MarketSnapshot, String> {
    let mut quotes = Vec::new();
    let mut errors = Vec::new();

    for (symbol, name) in [
        ("^GSPC", "标普500"),
        ("^IXIC", "纳斯达克"),
        ("^DJI", "道琼斯"),
        ("^VIX", "VIX"),
        ("^N225", "日经225"),
        ("^GDAXI", "德国DAX"),
    ] {
        match fetch_yahoo(client, symbol).await {
            Ok(Some(quote)) => quotes.push(Quote {
                name: name.to_owned(),
                ..quote
            }),
            Ok(None) => errors.push(format!("{symbol}: 无数据")),
            Err(error) => errors.push(format!("{symbol}: {error}")),
        }
        // 串行请求之间留一点间隔，避免被限流（实测连续 9 次会 403）。
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    match fetch_eastmoney(client).await {
        Ok(mut rows) => quotes.append(&mut rows),
        Err(error) => errors.push(format!("东方财富: {error}")),
    }

    if quotes.is_empty() {
        return Err(if errors.is_empty() {
            "没有拿到任何指数".to_owned()
        } else {
            errors.join("；")
        });
    }

    let vix = quotes.iter().find(|quote| quote.symbol == "^VIX");
    Ok(MarketSnapshot {
        as_of: now.to_rfc3339(),
        vix: vix.map(|quote| quote.price),
        vix_change_pct: vix.map(|quote| quote.change_pct),
        quotes,
    })
}

async fn fetch_yahoo(client: &reqwest::Client, symbol: &str) -> Result<Option<Quote>, String> {
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=2d",
        symbol
    );
    let response = client
        .get(url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Referer", "https://finance.yahoo.com/")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let json: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let result = json
        .get("chart")
        .and_then(|chart| chart.get("result"))
        .and_then(|result| result.as_array())
        .and_then(|rows| rows.first())
        .ok_or_else(|| "响应缺少 chart.result".to_owned())?;
    let meta = result.get("meta").ok_or_else(|| "缺少 meta".to_owned())?;
    let price = meta
        .get("regularMarketPrice")
        .and_then(|value| value.as_f64())
        .filter(|price| *price > 0.0)
        .ok_or_else(|| "缺少价格".to_owned())?;
    let previous = meta
        .get("chartPreviousClose")
        .and_then(|value| value.as_f64())
        .or_else(|| meta.get("previousClose").and_then(|value| value.as_f64()))
        .unwrap_or(price);
    let change_pct = if previous > 0.0 {
        (price - previous) / previous * 100.0
    } else {
        0.0
    };
    Ok(Some(Quote {
        symbol: symbol.to_owned(),
        name: symbol.to_owned(),
        price,
        change_pct,
    }))
}

async fn fetch_eastmoney(client: &reqwest::Client) -> Result<Vec<Quote>, String> {
    // 1.000001 上证、0.399001 深证、0.399006 创业板、100.HSI 恒生。
    let url = "https://push2.eastmoney.com/api/qt/ulist.np/get\
               ?fltt=2&secids=1.000001,0.399001,0.399006,100.HSI\
               &fields=f2,f3,f4,f12,f14";
    let response = client
        .get(url)
        .header("Referer", "https://quote.eastmoney.com/")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let json: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    let rows = json
        .get("data")
        .and_then(|data| data.get("diff"))
        .and_then(|diff| diff.as_array())
        .ok_or_else(|| "响应缺少 data.diff".to_owned())?;
    let mut quotes = Vec::new();
    for row in rows {
        let Some(price) = row.get("f2").and_then(|value| value.as_f64()) else {
            continue;
        };
        let Some(change) = row.get("f3").and_then(|value| value.as_f64()) else {
            continue;
        };
        let Some(name) = row.get("f14").and_then(|value| value.as_str()) else {
            continue;
        };
        let symbol = row
            .get("f12")
            .and_then(|value| value.as_str())
            .unwrap_or(name);
        quotes.push(Quote {
            symbol: symbol.to_owned(),
            name: name.to_owned(),
            price,
            change_pct: change,
        });
    }
    Ok(quotes)
}

// ── 打分 ────────────────────────────────────────────────────────────────

/// 关键词 → 类别。顺序即优先级：先命中的类别决定权重。
const CATEGORY_KEYWORDS: &[(&str, f64, &[&str])] = &[
    (
        "rate",
        1.00,
        &[
            "美联储",
            "FOMC",
            "利率决议",
            "鲍威尔",
            "加息",
            "降息",
            "联邦基金",
        ],
    ),
    (
        "inflation",
        0.95,
        &["CPI", "PPI", "非农", "失业率", "PCE", "通胀"],
    ),
    (
        "china_policy",
        0.95,
        &[
            "央行",
            "降准",
            "降息",
            "LPR",
            "财政部",
            "国常会",
            "政治局",
            "国务院",
        ],
    ),
    (
        "trade_geo",
        0.90,
        &["关税", "制裁", "出口管制", "地缘", "冲突", "停火", "封锁"],
    ),
    (
        "qdii",
        0.90,
        &["QDII", "限购", "暂停申购", "外汇额度", "跨境ETF"],
    ),
    (
        "market_move",
        0.85,
        &["暴跌", "熔断", "大跌", "重挫", "跳水", "崩盘"],
    ),
    ("commodity", 0.80, &["黄金", "金价", "原油", "油价", "避险"]),
];

/// 纯观点/预测类标题：直接丢，不给分。事实类动词优先。
const OPINION_WORDS: &[&str] = &[
    "观点",
    "展望",
    "预测",
    "前瞻",
    "分析师",
    "研报",
    "目标价",
    "策略会",
    "建议",
    "看好",
    "看空",
    "有望",
    "或将",
    "预计",
];

/// 评论、解读、预览类标题的标记词。
///
/// 只在这类标题**没有**强事实动词时生效：「美联储宣布降息，机构解读影响」
/// 仍是事实（有「宣布」），「招商证券：这次国常会有何不寻常？」则是评论。
/// 真实的 CPI / 非农 / 决议标题通常带「公布、宣布、决定、上调、下调」，
/// 不会因为这张表被误杀；而不带这些动词的，多半是「怎么看 / 如何走 /
/// 一张表看懂」——用户需要的是发生了什么，不是别人的看法。
const COMMENTARY_WORDS: &[&str] = &[
    "看点",
    "日程",
    "如何走",
    "怎么走",
    "怎么看",
    "有何",
    "一张表",
    "看懂",
    "别慌",
    "换换手",
    "规律",
    "不寻常",
    "学习",
    "解读",
    "点评",
    "首席",
    "彻底信了",
    "恐",
    "考验",
    "外媒批",
    "时评",
    "定调",
    "定局",
    "市场参考",
    "变数",
    "押注",
    "券商",
    "重磅发声",
    "大救市",
    "独缺",
    "预期",
    "势创",
    "政策底",
    "彰显",
    "多头",
    "空头",
];

const FACT_WORDS: &[&str] = &[
    "宣布",
    "公布",
    "决定",
    "落地",
    "正式",
    "通过",
    "签署",
    "实施",
    "上调",
    "下调",
    "维持",
    "暂停",
    "重启",
    "确认",
    "上涨",
    "下跌",
    "增长",
    "回落",
    "高于",
    "低于",
    "持平",
    "创新高",
    "创新低",
    "升至",
    "降至",
];

/// 只有这些动词能把「评论标题」升级成「事件标题」。
///
/// 与 [`FACT_WORDS`] 分开：数据描述（上涨、增长、下调）也常出现在评论里
/// （「下调押注」「GDP 增长大超预期」），不能拿它们给评论开绿灯。
const STRONG_FACT_WORDS: &[&str] = &[
    "宣布", "公布", "决定", "发布", "通过", "签署", "实施", "落地",
];

/// 官方/通讯社来源优先。
const OFFICIAL_SOURCES: &[&str] = &[
    "新华社",
    "央视",
    "人民日报",
    "人民银行",
    "美联储",
    "财政部",
    "统计局",
    "证监会",
    "路透",
    "Reuters",
    "彭博",
    "Bloomberg",
    "美联社",
    "AP",
    "华尔街日报",
    "WSJ",
    "金融时报",
    "FT",
    "Xinhua",
    "CCTV",
    "PBOC",
];
const MAINSTREAM_SOURCES: &[&str] = &[
    "财新",
    "第一财经",
    "证券时报",
    "中国证券报",
    "上海证券报",
    "财联社",
    "华尔街见闻",
    "界面",
    "21世纪",
    "经济观察",
    "每日经济",
    "澎湃",
    "ThePaper",
    "Caixin",
    "Yicai",
    "CLS",
    "Wallstreetcn",
];

/// 事件 → 影响腿。确定性映射，模型不参与。
pub fn legs_for(category: &str) -> Vec<String> {
    let legs: &[&str] = match category {
        "rate" | "inflation" => &["美股", "逆周期"],
        "china_policy" => &["A股"],
        "trade_geo" => &["美股", "A股"],
        "qdii" => &["美股"],
        "market_move" => &["美股", "A股"],
        "commodity" => &["逆周期"],
        _ => &[],
    };
    legs.iter().map(|leg| (*leg).to_owned()).collect()
}

/// 给一条事件打分。纯函数：同样的输入永远同样的分。
pub fn score(item: &FeedItem, market: Option<&MarketSnapshot>, now: DateTime<Local>) -> EventScore {
    let mut reasons = Vec::new();
    let title = item.title.as_str();

    if is_commentary(title) {
        return EventScore {
            total: 0.0,
            category: "commentary".to_owned(),
            tier: Tier::None,
            signals: Vec::new(),
            legs: Vec::new(),
            reasons: vec!["评论/预览/问句式标题，直接丢弃".to_owned()],
        };
    }

    let opinion = OPINION_WORDS.iter().any(|word| title.contains(word));
    let factual = FACT_WORDS.iter().any(|word| title.contains(word));
    if opinion && !factual {
        return EventScore {
            total: 0.0,
            category: "opinion".to_owned(),
            tier: Tier::None,
            signals: Vec::new(),
            legs: Vec::new(),
            reasons: vec!["观点/预测类标题，直接丢弃".to_owned()],
        };
    }

    let (category, weight, signals) = CATEGORY_KEYWORDS
        .iter()
        .find_map(|(category, weight, words)| {
            let hits: Vec<String> = words
                .iter()
                .filter(|word| title.contains(**word))
                .map(|word| (*word).to_owned())
                .collect();
            (!hits.is_empty()).then(|| ((*category).to_owned(), *weight, hits))
        })
        .unwrap_or_else(|| {
            // 主题本身也是弱类别：Google News 的 query 命中了，但标题没出现
            // 关键词，按主题给一个基础权重。
            let topic_weight = FEEDS
                .iter()
                .find(|(topic, _)| *topic == item.topic)
                .map(|(_, _)| 0.55)
                .unwrap_or(0.0);
            (item.topic.clone(), topic_weight, Vec::new())
        });

    if weight <= 0.0 {
        return EventScore {
            total: 0.0,
            category,
            tier: Tier::None,
            signals,
            legs: Vec::new(),
            reasons: vec!["未命中任何类别".to_owned()],
        };
    }

    let age = item
        .published()
        .map(|at| now - at)
        .unwrap_or_else(|| Duration::hours(12));
    let recency = if age <= Duration::hours(6) {
        1.0
    } else if age <= Duration::hours(24) {
        0.8
    } else if age <= Duration::hours(48) {
        0.5
    } else {
        0.2
    };
    if age > Duration::hours(48) {
        return EventScore {
            total: 0.0,
            category,
            tier: Tier::None,
            signals,
            legs: Vec::new(),
            reasons: vec![format!("超过 48 小时（{:.0}h），不开口", age.num_hours())],
        };
    }

    let source_tier = if OFFICIAL_SOURCES
        .iter()
        .any(|name| item.source.contains(name))
    {
        1.0
    } else if MAINSTREAM_SOURCES
        .iter()
        .any(|name| item.source.contains(name))
    {
        0.85
    } else {
        0.65
    };

    let mut total = recency * 0.5 + weight * 0.4 + source_tier * 0.1;
    reasons.push(format!("时效 {recency:.2}"));
    reasons.push(format!("类别 {category}({weight:.2})"));
    reasons.push(format!("来源 {source_tier:.2}"));

    // 市场异动幅度：只有指数级行情才加分，新闻标题里的「暴跌」不重复加。
    let mut magnitude = 0.0;
    if let Some(market) = market {
        let max_change = market.max_abs_change();
        if max_change >= 3.0 {
            magnitude += 0.15;
        }
        if max_change >= 5.0 {
            magnitude += 0.10;
        }
        if market.vix.is_some_and(|vix| vix >= 25.0) {
            magnitude += 0.10;
        }
        if market.vix_change_pct.is_some_and(|change| change >= 20.0) {
            magnitude += 0.05;
        }
    }
    if magnitude > 0.0 {
        reasons.push(format!("行情幅度 +{magnitude:.2}"));
    }
    total = (total + magnitude).min(1.3);

    let tier = if total >= 1.0 {
        Tier::Alert
    } else if total >= 0.55 {
        Tier::Brief
    } else {
        Tier::None
    };

    let mut signals = signals;
    // 数字是事件指纹的一部分：降息 25bp 与 50bp 是两条事件。
    for token in digits_in(title) {
        if !signals.contains(&token) {
            signals.push(token);
        }
    }
    signals.sort();
    signals.dedup();

    EventScore {
        total,
        category: category.clone(),
        tier,
        signals,
        legs: legs_for(&category),
        reasons,
    }
}

/// 评论/预览/问句标题：没有强事实动词时一律丢弃。
fn is_commentary(title: &str) -> bool {
    if STRONG_FACT_WORDS.iter().any(|word| title.contains(word)) {
        return false;
    }
    if title.contains('？') || title.contains('?') {
        return true;
    }
    if is_personal_column(title) {
        return true;
    }
    COMMENTARY_WORDS.iter().any(|word| title.contains(word))
}

/// 机构头衔里常见的字。标题前缀含这些字，就当「机构：内容」而不是
/// 「作者：内容」——「国常会：加力发挥国家队作用」是政策原文，
/// 「赵建：国常会打响第一枪」才是个人专栏。
const ORG_CHARS: &[char] = &[
    '部', '委', '会', '行', '局', '院', '司', '社', '网', '报', '台', '署', '厅', '办', '国', '市',
    '省', '县', '区', '联', '央', '监', '所', '股', '基', '银', '证',
];

/// 少数没有机构字、但确实是机构的短前缀。名单短，宁可漏也不误杀。
const ORG_PREFIXES: &[&str] = &[
    "白宫", "欧盟", "美方", "中方", "日方", "韩方", "俄方", "乌方",
];

/// 个人专栏/署名的两种高精度形态：
///
/// 1. `张三：…` —— 冒号前是 2–3 个纯汉字的人名；
/// 2. `弦子的山海经｜…` —— 竖线前是栏目名。
///
/// 这类标题讲的是「某人怎么看」，不是「发生了什么」。只认这两种，
/// 不做模糊猜测：误杀一条政策原文的代价远大于漏掉一条专栏。
fn is_personal_column(title: &str) -> bool {
    if is_column_with_separator(title) {
        return true;
    }
    let Some((head, _)) = title.split_once(['：', ':']) else {
        return false;
    };
    let head = head.trim();
    let chars: Vec<char> = head.chars().collect();
    if !(2..=3).contains(&chars.len()) {
        return false;
    }
    if !chars
        .iter()
        .all(|ch| ('\u{4e00}'..='\u{9fff}').contains(ch))
    {
        return false;
    }
    if ORG_PREFIXES.contains(&head) {
        return false;
    }
    !chars.iter().any(|ch| ORG_CHARS.contains(ch))
}

/// `栏目名｜标题`：竖线前没有数字、不超过 12 个字的，是栏目而不是并列信息。
fn is_column_with_separator(title: &str) -> bool {
    let Some((head, _)) = title.split_once(['｜', '|']) else {
        return false;
    };
    let head = head.trim();
    head.chars().count() <= 12 && !head.chars().any(|ch| ch.is_ascii_digit())
}

fn digits_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            current.push(ch);
        } else if !current.is_empty() {
            out.push(current.clone());
            current.clear();
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// 事件指纹：同类 + 关键词 + 数字。不同媒体的同一件事会得到同一个键，
/// ledger 的去重因此跨来源生效。
pub fn event_key(score: &EventScore, item: &FeedItem) -> String {
    if score.signals.is_empty() {
        let normalized: String = item
            .title
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .take(16)
            .collect();
        return format!("{}:{normalized}", score.category);
    }
    format!("{}:{}", score.category, score.signals.join("+"))
}

// ── 候选 ────────────────────────────────────────────────────────────────

/// 同一主题的市场事件在多少小时内只提醒一次。
///
/// 主题 = 打分类别（`rate` / `inflation` / `china_policy` …）。两条美联储
/// 消息（哪怕关键词与数字不同）属于同一主题，第二条只留痕不弹。
pub const MARKET_TOPIC_GAP_HOURS: i64 = 24;

/// 一条「本来会弹、被同主题去重拦下」的市场事件。
#[derive(Debug, Clone)]
pub struct SuppressedEvent {
    pub candidate: SpeakCandidate,
    pub detail: String,
}

/// 一轮市场判定结果：要说的 + 被抑制留痕的。
#[derive(Debug, Clone, Default)]
pub struct RadarRows {
    pub candidates: Vec<SpeakCandidate>,
    pub suppressed: Vec<SuppressedEvent>,
}

/// 同一主题的市场事件是否还在 24 小时抑制窗口内。
///
/// 与 [`candidates_with_suppressed`] 共用同一条规则；单独抽出来是为了
/// 让这条「12-08 两条美联储新闻只提醒一次」的约束能被单测直接锁住。
pub fn same_topic_suppressed(
    ledger: &SpeakLedger,
    score: &EventScore,
    now: DateTime<Local>,
) -> bool {
    ledger.market_topic_spoken_since(
        &score.category,
        now - Duration::hours(MARKET_TOPIC_GAP_HOURS),
    )
}

/// 从事件库里挑出此刻该说的候选。`ledger` 只用于去重与间隔，不改判定规则。
pub fn candidates(
    now: DateTime<Local>,
    config: &RadarConfig,
    policy: &SpeakPolicy,
    ledger: &SpeakLedger,
) -> Vec<SpeakCandidate> {
    candidates_with_suppressed(now, config, policy, ledger).candidates
}

/// 同 [`candidates`]，同时返回被同主题去重拦下的事件，供调用方写审计。
pub fn candidates_with_suppressed(
    now: DateTime<Local>,
    config: &RadarConfig,
    policy: &SpeakPolicy,
    ledger: &SpeakLedger,
) -> RadarRows {
    if !config.enabled {
        return RadarRows::default();
    }
    let dedupe_cutoff = now - Duration::days(policy.dedupe_days.max(1));
    let topic_cutoff = now - Duration::hours(MARKET_TOPIC_GAP_HOURS);

    let mut scored = evaluate(now);
    scored.retain(|(_, score)| score.total >= config.brief_threshold);
    for (_, score) in &mut scored {
        score.tier = tier_for(score.total, config);
    }
    scored.retain(|(_, score)| score.tier != Tier::None);

    let mut out = RadarRows::default();

    // 突发：最高分且未说过的事件，两条之间至少隔 `market_min_gap_minutes`。
    if let Some((item, score)) = scored.iter().find(|(item, score)| {
        score.tier == Tier::Alert
            && score.total >= config.alert_threshold
            && !ledger.spoke_about(&trigger_for(item, score), dedupe_cutoff)
    }) {
        let candidate = SpeakCandidate {
            reason: SpeakReason::MarketEvent,
            trigger: trigger_for(item, score),
            draft: banner_for(item, score, now),
            chat: Some(event_chat(item, score)),
        };
        // 同主题 24h 只提醒一次：第二条不再弹，写进抑制审计。
        if same_topic_suppressed(ledger, score, now) {
            let key = format!("suppressed:{}", candidate.trigger);
            if !ledger.suppressed_about(&key, topic_cutoff) {
                out.suppressed.push(SuppressedEvent {
                    detail: format!(
                        "同主题（{}）{} 小时内已提醒过，本次只留痕不重复弹",
                        score.category, MARKET_TOPIC_GAP_HOURS
                    ),
                    candidate,
                });
            }
        } else {
            let gap = Duration::minutes(policy.market_min_gap_minutes.max(1));
            let recent = ledger.last_reason_at(SpeakReason::MarketEvent);
            if recent.is_none_or(|last| now - last >= gap) {
                out.candidates.push(candidate);
            }
        }
    }

    // 简报：只在配置的整点生成；同一时段一天只发一次。
    if let Some(slot) = brief_slot(now, config) {
        let trigger = format!("brief:{}:{slot:04}", now.format("%Y-%m-%d"));
        if !ledger.spoke_about(&trigger, now - Duration::days(2)) {
            let top: Vec<&(FeedItem, EventScore)> = scored
                .iter()
                .filter(|(_, score)| score.total >= config.brief_threshold)
                .take(MAX_BRIEF_ITEMS)
                .collect();
            // 没有够格的事件时，指数本身就是外部环境：行情新鲜就照发，
            // 只是内容变成「今天外面涨跌如何、没有大事」。
            if !top.is_empty() || market_line().is_some() {
                out.candidates.push(SpeakCandidate {
                    reason: SpeakReason::MarketBrief,
                    trigger,
                    draft: brief_banner(slot, &top),
                    chat: Some(brief_chat(&top)),
                });
            }
        }
    }

    out
}

fn trigger_for(item: &FeedItem, score: &EventScore) -> String {
    format!("event:{}", event_key(score, item))
}

/// 会话版：一条事件的事实卡。横幅只有一句话，这里给出来源、时刻、链接
/// 与影响腿——「点开看影响」点开后应该真的有东西看。
///
/// 文案是确定性模板，不预测、不给买卖点；模型之后若被要求解释，也只能
/// 引用这一段里的事实。
pub fn event_chat(item: &FeedItem, score: &EventScore) -> String {
    let mut out = String::new();
    out.push_str(&format!("外部事件：{}\n", item.title));
    out.push_str(&format!(
        "来源：{} · {}\n",
        item.source,
        short_time(&item.published_at)
    ));
    if !score.legs.is_empty() {
        out.push_str(&format!("相关腿：{}\n", score.legs.join("/")));
    }
    out.push_str(&format!("原文：{}\n", item.url));
    out.push_str("这是背景信息，不是买卖信号；目标仓位与本月计划不变。要细看我可以陪你拆开讲。");
    out
}

/// 简报的会话版：一屏能看完的清单，每条都带来源、时刻与链接。
pub fn brief_chat(rows: &[&(FeedItem, EventScore)]) -> String {
    let mut out = String::new();
    // 行情排在事件前面：它是「今天外面怎么样」最直接的一句话，
    // 没有够格的新闻时也不能缺席。
    if let Some(line) = market_line() {
        out.push_str(&line);
        out.push('\n');
    }
    if rows.is_empty() {
        out.push_str("最近 48 小时没有达到简报门槛的事件。\n");
    } else {
        out.push_str(&format!("值得知道的事（{} 条）：\n", rows.len()));
        for (item, score) in rows {
            out.push_str(&format!(
                "- {}（{}，{}）{}\n",
                item.title,
                item.source,
                short_time(&item.published_at),
                item.url
            ));
            if !score.legs.is_empty() {
                out.push_str(&format!("  相关腿：{}\n", score.legs.join("/")));
            }
        }
    }
    out.push_str("以上是背景信息，不构成买卖建议，也不会改变目标仓位。");
    out
}

/// 按配置阈值划分等级。`None` 的条目只入库、不说话。
pub fn tier_for(total: f64, config: &RadarConfig) -> Tier {
    if total >= config.alert_threshold {
        Tier::Alert
    } else if total >= config.brief_threshold {
        Tier::Brief
    } else {
        Tier::None
    }
}

/// 事件库里 48 小时内全部条目的当前打分，按分数倒序。
///
/// 公开是为了审计：`mns-butler news --why` 用同一份输入复算「为什么是它、
/// 为什么没说」，不需要另一套打分代码。
pub fn evaluate(now: DateTime<Local>) -> Vec<(FeedItem, EventScore)> {
    let market = market_snapshot(26);
    let mut scored: Vec<(FeedItem, EventScore)> = load_items()
        .into_iter()
        .filter(|item| {
            item.published()
                .is_none_or(|at| now - at <= Duration::hours(48))
        })
        .map(|item| {
            let score = score(&item, market.as_ref(), now);
            (item, score)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total.total_cmp(&a.1.total));
    scored
}

/// 48 小时内达到简报门槛的事件条数。
///
/// 设置页只用它回答「抓到了东西没有」，因此不碰账本、不判定该不该开口：
/// 与 [`candidates`] 共用同一套阈值，但把去重与静音留在守护进程里。
pub fn briefable_count(now: DateTime<Local>, config: &RadarConfig) -> usize {
    evaluate(now)
        .into_iter()
        .filter(|(_, score)| {
            score.total >= config.brief_threshold && tier_for(score.total, config) != Tier::None
        })
        .count()
}

/// 突发横幅：只写事实与来源时刻，不超过 60 字，不含买卖点。
///
/// 标题来自外部媒体，可能自带「抄底」「目标价」这类词；横幅是被动打扰
/// 通道，命中禁用话术时退回中性文案，宁可少说也不把别人的预测念给用户。
pub fn banner_for(item: &FeedItem, _score: &EventScore, now: DateTime<Local>) -> String {
    let headline = clip(&item.title, 30);
    // 用发布时间而不是推送时刻：用户看到「12:40」时，那应该是事件发生的
    // 时间，不是我们这一轮恰好抓到的时刻。不是今天的要带月日，否则 47 小时
    // 前的旧闻会被读成「刚刚」。
    let clock = item
        .published()
        .map(|at| {
            if at.date_naive() == now.date_naive() {
                at.format("%H:%M").to_string()
            } else {
                at.format("%m-%d %H:%M").to_string()
            }
        })
        .unwrap_or_else(|| now.format("%H:%M").to_string());
    let source = clip(&item.source, 8);
    let candidates = [
        format!("{headline}（{source} {clock}）。点开看影响。"),
        format!("{}（{clock}）。点开看影响。", clip(&item.title, 34)),
        format!("外部市场有新消息（{source} {clock}）。点开看影响。"),
        "外部市场有新消息。点开看影响。".to_owned(),
    ];
    candidates
        .into_iter()
        .find(|text| {
            super::schedule::validate_notification(text).is_ok() && text.chars().count() <= 60
        })
        .unwrap_or_else(|| "外部市场有新消息。点开看影响。".to_owned())
}

/// 简报横幅：只说有几条、几点，不把标题堆进锁屏。
pub fn brief_banner(slot: u32, rows: &[&(FeedItem, EventScore)]) -> String {
    let clock = format!("{:02}:{:02}", slot / 60, slot % 60);
    // 只有行情、没有够格事件时，别写「0 条」——那读起来像抓取失败。
    let Some((item, _)) = rows.first() else {
        return format!("外部简报（{clock}）：行情已更新。点开看。");
    };
    let top = clip(&item.title, 22);
    let candidates = [
        format!("外部简报（{clock}）：{top} 等 {} 条。点开看。", rows.len()),
        format!("外部简报（{clock}）：{} 条待看。点开。", rows.len()),
        format!("外部简报（{clock}）：财经要点已更新。点开看。"),
    ];
    candidates
        .into_iter()
        .find(|text| {
            super::schedule::validate_notification(text).is_ok() && text.chars().count() <= 60
        })
        .unwrap_or_else(|| format!("外部简报（{clock}）已更新。点开看。"))
}

/// `True` 时这个时刻是简报时段（允许 ±2 分钟，闹钟可能晚几十秒）。
pub fn brief_slot(now: DateTime<Local>, config: &RadarConfig) -> Option<u32> {
    let minute = now.hour() * 60 + now.minute();
    config
        .brief_minutes
        .iter()
        .copied()
        .find(|slot| minute.abs_diff(*slot) <= 2)
}

/// 下一次雷达抓取时刻。规则：活跃时段内按 `interval_minutes` 递增，
/// 简报时刻额外插一条。跨天时从明天起点继续。
pub fn next_tick(now: DateTime<Local>, config: &RadarConfig) -> Option<DateTime<Local>> {
    if !config.enabled {
        return None;
    }
    let interval = config.interval_minutes.clamp(30, 720) as u32;
    let start = RADAR_START_HOUR * 60 + 10;
    let end = RADAR_END_HOUR * 60;
    let mut best: Option<DateTime<Local>> = None;
    for offset in 0..3 {
        let day: NaiveDate = now.date_naive() + Duration::days(offset);
        let mut minutes: Vec<u32> = Vec::new();
        let mut minute = start;
        while minute < end {
            minutes.push(minute);
            minute = minute.saturating_add(interval);
        }
        minutes.extend(config.brief_minutes.iter().copied());
        minutes.sort_unstable();
        minutes.dedup();
        for minute in minutes {
            let Some(at) = day
                .and_hms_opt(minute / 60, minute % 60, 0)
                .and_then(|naive| Local.from_local_datetime(&naive).single())
            else {
                continue;
            };
            if at <= now {
                continue;
            }
            if best.is_none_or(|current| at < current) {
                best = Some(at);
            }
        }
        if best.is_some() {
            break;
        }
    }
    best
}

// ── prompt 注入 ─────────────────────────────────────────────────────────

/// 最近 `hours` 小时内值得进上下文的事件行，按分数倒序。
pub fn recent_lines(hours: i64, limit: usize) -> Vec<String> {
    let now = Local::now();
    let market = market_snapshot(26);
    let cutoff = now - Duration::hours(hours);
    let mut scored: Vec<(FeedItem, EventScore)> = load_items()
        .into_iter()
        .filter(|item| item.published().is_some_and(|at| at >= cutoff))
        .map(|item| {
            let score = score(&item, market.as_ref(), now);
            (item, score)
        })
        .filter(|(_, score)| score.tier != Tier::None)
        .collect();
    scored.sort_by(|a, b| b.1.total.total_cmp(&a.1.total));
    scored
        .into_iter()
        .take(limit)
        .map(|(item, score)| {
            format!(
                "- {}（{}，{}）[{}] {}",
                item.title,
                item.source,
                short_time(&item.published_at),
                score.category,
                score.legs.join("/")
            )
        })
        .collect()
}

/// 行情刻度的一行摘要，给事实块/巡检用。
pub fn market_line() -> Option<String> {
    let snapshot = market_snapshot(26)?;
    let mut parts = Vec::new();
    for quote in snapshot.quotes.iter().take(8) {
        parts.push(format!("{} {:+.2}%", quote.name, quote.change_pct));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "行情（{}）：{}",
        short_time(&snapshot.as_of),
        parts.join("；")
    ))
}

/// 巡检/会话共用的外部环境块：一行行情 + 最近 36 小时的高分事件。
///
/// 没有数据就返回 `None`，调用方据此写「今日未取到」——不要拼一个空标题
/// 让模型误以为「没有消息就是好消息」。
pub fn environment_block(max_items: usize) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(line) = market_line() {
        parts.push(line);
    }
    let items = recent_lines(36, max_items.max(1));
    if !items.is_empty() {
        parts.push(format!(
            "近 36 小时值得知道的事件（按分数排序，未去掉重复主题）：\n{}",
            items.join("\n")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn short_time(at: &str) -> String {
    DateTime::parse_from_rfc3339(at)
        .map(|at| at.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| at.chars().take(16).collect())
}

fn clip(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

/// 把一次打分落进审计日志（`scored.jsonl`）。失败不影响主流程。
pub fn record_scored(event: &ScoredEvent) {
    if let Err(error) = append_jsonl(&scored_path(), event) {
        eprintln!("radar: 打分日志写入失败：{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 11, day, hour, minute, 0)
            .single()
            .unwrap()
    }

    fn item(title: &str, source: &str, hours_ago: i64, topic: &str) -> FeedItem {
        let published = Local::now() - Duration::hours(hours_ago);
        FeedItem {
            id: format!("{:016x}", fnv1a(title.as_bytes())),
            topic: topic.to_owned(),
            source: source.to_owned(),
            title: title.to_owned(),
            url: format!("https://example.com/{title}"),
            published_at: published.to_rfc3339(),
            summary: String::new(),
        }
    }

    #[test]
    fn 官方来源的新鲜利率决议达到突发阈值() {
        let score = score(
            &item("美联储宣布降息25个基点", "路透社", 2, "rate"),
            None,
            Local::now(),
        );
        assert_eq!(score.category, "rate");
        assert!(score.total >= 1.0, "实际 {}", score.total);
        assert_eq!(score.tier, Tier::Alert);
        assert!(score.legs.contains(&"美股".to_owned()));
        assert!(score.signals.contains(&"25".to_owned()));
    }

    #[test]
    fn 观点与预测类标题直接丢弃() {
        let score = score(
            &item("机构预测：美联储明年或降息三次", "某券商", 1, "rate"),
            None,
            Local::now(),
        );
        assert_eq!(score.tier, Tier::None);
        assert_eq!(score.category, "opinion");
    }

    #[test]
    fn 评论预览与问句不占突发名额() {
        let now = Local::now();
        for title in [
            "下周全球市场迎来多重考验！非农恐撼动美联储加息预期",
            "招商证券：这次国常会有何不寻常？",
            "10位券商首席最新解读：A股政策底已现",
            "一张表看懂！华尔街彻底信了",
            "外媒批美关税政策：这是最糟糕时刻的经济自残",
        ] {
            let score = score(&item(title, "某媒体", 1, "rate"), None, now);
            assert_eq!(score.tier, Tier::None, "{title} 实际 {}", score.total);
        }
        // 带强事实动词时，即使标题里有「解读」也仍算事实。
        let factual = score(
            &item("美联储宣布降息25个基点，机构解读影响", "路透社", 1, "rate"),
            None,
            now,
        );
        assert_eq!(factual.tier, Tier::Alert);
    }

    #[test]
    fn 署名专栏与栏目稿不算事件() {
        let now = Local::now();
        for title in [
            "赵建：国常会打响全球市场维稳第一枪_滚动新闻_财经",
            "赵伟：资本市场事关经济发展大局——国常会精神学习",
            "弦子的山海经｜停不下来的“美国关税”",
        ] {
            let score = score(&item(title, "某媒体", 1, "china_policy"), None, now);
            assert_eq!(score.tier, Tier::None, "{title} 实际 {}", score.total);
            assert_eq!(score.category, "commentary", "{title}");
        }

        // 「机构：内容」是原文通报，不能当成个人专栏丢掉。
        for title in [
            "国常会：加力发挥“国家队”稳市作用 进一步优化中央汇金公司的类“平准基金”功能",
            "商务部：坚决反对美对中国等经济体加征301关税",
            "白宫：美国将于下周实施新一轮关税",
        ] {
            let score = score(&item(title, "东方财富", 1, "china_policy"), None, now);
            assert_ne!(score.tier, Tier::None, "{title} 被误杀");
        }
    }

    #[test]
    fn 旧闻不开口() {
        let score = score(
            &item("美联储宣布降息25个基点", "路透社", 72, "rate"),
            None,
            Local::now(),
        );
        assert_eq!(score.tier, Tier::None);
    }

    #[test]
    fn 指数异动会加成分() {
        let market = MarketSnapshot {
            as_of: Local::now().to_rfc3339(),
            quotes: vec![Quote {
                symbol: "^IXIC".to_owned(),
                name: "纳斯达克".to_owned(),
                price: 100.0,
                change_pct: -5.2,
            }],
            vix: Some(28.0),
            vix_change_pct: Some(22.0),
        };
        let without = score(
            &item("纳指大跌", "财联社", 2, "market_move"),
            None,
            Local::now(),
        );
        let with = score(
            &item("纳指大跌", "财联社", 2, "market_move"),
            Some(&market),
            Local::now(),
        );
        assert!(with.total > without.total);
    }

    #[test]
    fn 同一事件不同媒体得到同一个指纹() {
        let a = item("美联储宣布降息25个基点", "路透社", 1, "rate");
        let b = item("美联储降息25个基点", "财联社", 1, "rate");
        let now = Local::now();
        assert_eq!(
            event_key(&score(&a, None, now), &a),
            event_key(&score(&b, None, now), &b)
        );
    }

    #[test]
    fn 简报时刻解析与匹配() {
        assert_eq!(parse_brief_times("08:10,20:40"), Some(vec![490, 1240]));
        assert_eq!(parse_brief_times("bad"), None);
        let config = RadarConfig::default();
        assert_eq!(brief_slot(at(28, 8, 11), &config), Some(490));
        assert_eq!(brief_slot(at(28, 9, 0), &config), None);
    }

    #[test]
    fn 下一次抓取落在活跃时段且不早于现在() {
        let config = RadarConfig::default();
        let tick = next_tick(at(28, 9, 0), &config).unwrap();
        assert_eq!(tick, at(28, 10, 10));
        let tick = next_tick(at(28, 22, 30), &config).unwrap();
        assert_eq!(tick.date_naive(), at(29, 0, 0).date_naive());
        assert_eq!(tick, at(29, 8, 10));
        // 凌晨重启不该立刻抓：时段外一律推到早上。
        assert!(!in_active_window(at(29, 3, 0)));
        assert!(in_active_window(at(29, 9, 0)));
    }

    #[test]
    fn 横幅不超过六十个字() {
        let long_item = item(
            "美联储宣布降息二十五个基点并表示将继续观察后续通胀数据变化",
            "路透社",
            1,
            "rate",
        );
        let scored = score(&long_item, None, Local::now());
        let banner = banner_for(&long_item, &scored, Local::now());
        assert!(banner.chars().count() <= 60, "{banner}");
        assert!(!banner.contains("抄底"));

        // 媒体标题自带买卖点话术时，横幅退回中性文案。
        let risky = item("机构喊抄底：建议买入美股", "某媒体", 1, "market_move");
        let risky_score = score(&risky, None, Local::now());
        let banner = banner_for(&risky, &risky_score, Local::now());
        assert!(!banner.contains("抄底"), "{banner}");
        assert!(!banner.contains("建议买入"), "{banner}");
    }

    #[test]
    fn 没有事件的简报只报行情() {
        // 490 = 08:10。
        let banner = brief_banner(490, &[]);
        assert!(banner.contains("08:10"), "{banner}");
        assert!(banner.contains("行情已更新"), "{banner}");
        assert!(!banner.contains("0 条"), "{banner}");
        assert!(super::super::schedule::validate_notification(&banner).is_ok());

        // 正文也不能只剩一句「0 条」：没有事件要说明白，边界话术照旧。
        let chat = brief_chat(&[]);
        assert!(chat.contains("没有达到简报门槛"), "{chat}");
        assert!(chat.contains("不构成买卖建议"), "{chat}");
        assert!(!chat.contains("（0 条）"), "{chat}");
    }

    #[test]
    fn rss_解析拿到标题来源与时间() {
        let xml = r#"<?xml version="1.0"?><rss><channel><item>
            <title>美联储宣布降息25个基点 - 路透社</title>
            <link>https://example.com/a</link>
            <pubDate>Sat, 28 Nov 2026 02:00:00 GMT</pubDate>
            <source url="https://reuters.com">路透社</source>
            <description>&lt;a href="x"&gt;摘要&lt;/a&gt;</description>
        </item></channel></rss>"#;
        let items = parse_rss(xml, "rate", at(28, 10, 0));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "美联储宣布降息25个基点");
        assert_eq!(items[0].source, "路透社");
        assert!(items[0].published().is_some());
        assert_eq!(items[0].summary, "摘要");
    }

    #[test]
    fn rss_实体引用不会丢字() {
        let xml = r#"<rss><channel><item>
            <title>英特尔 &amp; AMD 上涨</title>
            <link>https://example.com/a?x=1&amp;y=2</link>
            <pubDate>Sat, 28 Nov 2026 02:00:00 GMT</pubDate>
            <source>路透社</source>
        </item></channel></rss>"#;
        let items = parse_rss(xml, "rate", at(28, 10, 0));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "英特尔 & AMD 上涨");
        assert!(items[0].url.contains("x=1&y=2"), "实际 {}", items[0].url);
    }

    fn score_of(category: &str) -> EventScore {
        EventScore {
            total: 1.0,
            category: category.to_owned(),
            tier: Tier::Alert,
            signals: Vec::new(),
            legs: Vec::new(),
            reasons: Vec::new(),
        }
    }

    #[test]
    fn 同主题二十四小时内只提醒一次() {
        // 12-08 两条美联储新闻都属于 rate：第二条只留痕，不再弹。
        let now = at(8, 9, 30);
        let mut ledger = SpeakLedger::default();
        ledger.records.push(crate::butler::schedule::SpeakRecord {
            at: now - Duration::hours(2),
            trigger: "event:rate:美联储".to_owned(),
            reason: SpeakReason::MarketEvent,
        });
        assert!(same_topic_suppressed(&ledger, &score_of("rate"), now));
        assert!(!same_topic_suppressed(&ledger, &score_of("inflation"), now));
        // 24 小时窗口之后放行。
        assert!(!same_topic_suppressed(
            &ledger,
            &score_of("rate"),
            now + Duration::hours(23)
        ));
    }
}
