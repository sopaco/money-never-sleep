use anyhow::{Context, Result};
use chrono::Local;
use rusqlite::{Connection, params};

use crate::models::{Position, Transaction};

/// 最新一条恐贪快照（完整字段）。CNN 获取失败时的降级数据源。
/// 注：区间标签不存这里——降级时用当前配置从分数重算，保证与
/// 正常路径同口径（历史落库的 rating 可能来自旧阈值）。
#[derive(Debug, Clone)]
pub struct FearGreedSnapshot {
    pub date: chrono::NaiveDate,
    pub score: f64,
    pub previous_close: Option<f64>,
    pub previous_1_week: Option<f64>,
    pub previous_1_month: Option<f64>,
    pub previous_1_year: Option<f64>,
}

/// 外部现金流台账条目（C1）。买卖交易**不进此表**——那是组合内部的
/// 现金↔持仓转换；XIRR 只需要外部资金进出。
#[derive(Debug, Clone)]
pub struct CashFlow {
    /// 行 id。当前仅作排序锚（ORDER BY id DESC），保留为将来
    /// 纠错入口（如删除误记流水）的句柄。
    #[allow(dead_code)]
    pub id: i64,
    pub flow_date: chrono::NaiveDate,
    /// 有符号金额：入金/期初为正，出金为负，adjust 为新旧余额之差
    pub amount: f64,
    /// deposit / withdraw / opening / adjust
    pub kind: String,
    pub note: Option<String>,
}

/// 一条腿的每日快照（实际总资产口径）。与 `portfolio_snapshots` 同日写入，
/// 让「今日变化」能回答「这条腿昨天偏向多少、今天偏向多少」——聚合快照只有
/// 现金/持仓/总资产三个数，推不出腿级偏离。
#[derive(Debug, Clone, PartialEq)]
pub struct LegSnapshot {
    pub category: String,
    pub value: f64,
    pub drift_pp: f64,
}

/// 某一天的总资产快照（读档用，包含分项）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PortfolioSnapshotRow {
    pub date: chrono::NaiveDate,
    pub cash: f64,
    pub holdings_value: f64,
    pub total_value: f64,
}

/// 要写入的当日资产曲线快照（`portfolio_snapshots` 一行）。
///
/// 与读档用的 [`PortfolioSnapshotRow`] 分开：写入还要带当日决策分数，
/// 读档不需要；两者字段含义相同但用途不同，混用会让读路径平白多一个
/// 永远为 None 的字段。
#[derive(Debug, Clone, Copy)]
pub struct DailySnapshot {
    pub date: chrono::NaiveDate,
    pub cash: f64,
    pub holdings_value: f64,
    pub total_value: f64,
    /// 当日决策分数（降级时即降级所用的分数）
    pub fear_score: Option<f64>,
}

pub struct Database {
    conn: Connection,
}

/// 多进程共库的底层调优：WAL + busy_timeout。
///
/// butlerd 常驻读、GUI / CLI 随手写的形态下，默认 rollback journal 会在
/// 读写相撞时直接抛 `SQLITE_BUSY`；WAL 允许一写多读并存，busy_timeout
/// 再兜住短暂的迁移窗口。`journal_mode` 是库文件的持久属性：升级后第一个
/// 可写连接一次性完成迁移，之后的设置是幂等 no-op，因此失败不阻断打开
/// （退回 rollback journal 时 busy_timeout 仍然挡着 BUSY）。
fn tune(conn: &Connection) {
    if let Err(error) = conn.busy_timeout(std::time::Duration::from_secs(5)) {
        eprintln!("数据库 busy_timeout 设置失败：{error}");
    }
    // journal_mode 的 PRAGMA 会回一行结果，`pragma_update` 不收带结果的
    // 语句，直接按查询读回。
    if let Err(error) = conn.query_row("PRAGMA journal_mode=WAL", [], |_row| Ok(())) {
        eprintln!("数据库 WAL 模式设置失败（沿用现有 journal 模式）：{error}");
    }
}

/// 把可选的交易日期解析成落库用的 `YYYY-MM-DD`。
///
/// 传 `None` 取今天；未来日期一律拒绝——补录只能用过去的日期，否则
/// 最短持有期与回撤序列会把尚未发生的事算成已经发生。
fn resolve_trade_date(on: Option<chrono::NaiveDate>) -> Result<String> {
    let today = Local::now().date_naive();
    let day = on.unwrap_or(today);
    if day > today {
        anyhow::bail!("交易日期 {day} 晚于今天 {today}：不能记录尚未发生的交易");
    }
    Ok(day.format("%Y-%m-%d").to_string())
}

/// 一条价格的两处写入：positions 的现行价 + price_history 的逐日记录。
///
/// 收 `&Connection` 而不是 `&Database`：单条更新走 autocommit，批量更新
/// 把事务句柄（`Transaction` 解引用到 `Connection`）传进来，于是 SQL 与
/// 「未找到资产」判定只有一份，单条/批量不会算出两种口径。
fn write_price(
    conn: &Connection,
    code: &str,
    price: f64,
    as_of: Option<chrono::NaiveDate>,
) -> Result<()> {
    let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let rows = conn.execute(
        "UPDATE positions SET current_price = ?, updated_at = ? WHERE asset_code = ?",
        params![price, now, code],
    )?;
    if rows == 0 {
        anyhow::bail!("未找到资产: {}", code);
    }
    // C4 价格历史积累：任何价格落库（update-prices 批量 / mns price 手动）
    // 同价 upsert 进 price_history，趋势锚的 12 个月倒计时由此开始走。
    // 同日重跑覆盖而非重复（当日终态语义，与 portfolio_snapshots 一致）。
    //
    // `as_of = None` **必须写成 NULL，不能落成今天**：手动价、天天基金
    // JSONP 兜底、升级前的老记录都拿不到可靠价值日，落成今天会让滞后
    // 净值重新冒充「今日涨跌」。NULL 的语义是「不知道，按未更新处理」。
    let today = Local::now().date_naive();
    let nav_date = as_of.map(|day| day.format("%Y-%m-%d").to_string());
    conn.execute(
        "INSERT INTO price_history (asset_code, price, price_date, nav_date) VALUES (?, ?, ?, ?)
         ON CONFLICT(asset_code, price_date) DO UPDATE SET
            price = excluded.price,
            nav_date = excluded.nav_date",
        params![code, price, today.format("%Y-%m-%d").to_string(), nav_date],
    )?;
    Ok(())
}

/// 写入一天的资产曲线快照（同日重跑覆盖，保持「当日终态」语义）。
///
/// 与 `write_leg_snapshots` 一样收 `&Connection`：单表写入走 autocommit，
/// [`Database::record_daily_snapshots`] 把同一个事务句柄传进来，两处共用
/// 一份 SQL。
fn write_portfolio_snapshot(conn: &Connection, snapshot: &DailySnapshot) -> Result<()> {
    conn.execute(
        "INSERT INTO portfolio_snapshots (snap_date, cash, holdings_value, total_value, fear_score, updated_at)
         VALUES (?, ?, ?, ?, ?, datetime('now'))
         ON CONFLICT(snap_date) DO UPDATE SET
            cash = excluded.cash,
            holdings_value = excluded.holdings_value,
            total_value = excluded.total_value,
            fear_score = excluded.fear_score,
            updated_at = excluded.updated_at",
        params![
            snapshot.date.format("%Y-%m-%d").to_string(),
            snapshot.cash,
            snapshot.holdings_value,
            snapshot.total_value,
            snapshot.fear_score
        ],
    )?;
    Ok(())
}

/// 写入一天的腿快照。空列表不写任何行（没有持仓时报告仍会写资产快照）。
fn write_leg_snapshots(
    conn: &Connection,
    date: chrono::NaiveDate,
    rows: &[LegSnapshot],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let date = date.format("%Y-%m-%d").to_string();
    for row in rows {
        conn.execute(
            "INSERT INTO leg_snapshots (snap_date, category, value, drift_pp)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(snap_date, category) DO UPDATE SET
                value = excluded.value,
                drift_pp = excluded.drift_pp",
            params![date, row.category, row.value, row.drift_pp],
        )?;
    }
    Ok(())
}

impl Database {
    pub fn open() -> Result<Self> {
        Self::open_at(&crate::config::AppConfig::db_path()?)
    }

    /// 只读连接：给「只判定、不记账」的调用方（管家守护进程的事实计算）。
    ///
    /// 访问边界钉在连接标志上，比约定可靠——守护进程想写也没有写路径。
    /// WAL 库的只读访问在「库被干净关闭（WAL 已 checkpoint）」或「有别的
    /// 连接开着」时成立；两样都不满足时打开失败，调用方按「暂无账本」
    /// 处理，下一次可写打开即恢复。
    pub fn open_read_only() -> Result<Self> {
        let path = crate::config::AppConfig::db_path()?;
        Self::open_read_only_at(&path)
    }

    fn open_at(path: &std::path::Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打开数据库失败: {}", path.display()))?;
        tune(&conn);
        let db = Self { conn };
        db.init_tables()?;
        db.ensure_cash_flow_opening()?;
        Ok(db)
    }

    fn open_read_only_at(path: &std::path::Path) -> Result<Self> {
        // 只读连接不能建表，所以「库不存在」与「库存在但没初始化过」都要
        // 在打开前变成一句人话；否则用户会看到 `unable to open database
        // file` 或 `no such table: positions`，那不是给用户看的信息。
        if !path.exists() {
            anyhow::bail!(
                "还没有账本：{} 不存在。先运行 `mns init` 初始化，或用 `mns cash deposit` 记一笔入金。",
                path.display()
            );
        }
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("打开数据库失败（只读）: {}", path.display()))?;
        // 只读连接同样可能撞上短暂锁（如另一进程正在迁移 journal 模式）：
        // 等待而不是立刻报错。
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("设置 busy_timeout 失败")?;
        let db = Self { conn };
        db.ensure_initialized()?;
        Ok(db)
    }

    /// 只读连接的第一步：确认这个库真的初始化过。
    ///
    /// `Database::open()` 会顺手建表，只读连接不会——空库上直接查询只会抛
    /// `no such table`。在连接层把这件事判掉，错误能落到「先 mns init」。
    fn ensure_initialized(&self) -> Result<()> {
        let initialized: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'positions')",
            [],
            |row| row.get(0),
        )?;
        if !initialized {
            anyhow::bail!("账本还没有初始化（库里没有表）。先运行 `mns init`。");
        }
        Ok(())
    }

    fn init_tables(&self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS cash (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                balance REAL NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS positions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_code TEXT NOT NULL UNIQUE,
                asset_name TEXT NOT NULL,
                category TEXT NOT NULL,
                shares REAL NOT NULL DEFAULT 0,
                cost_price REAL NOT NULL DEFAULT 0,
                current_price REAL,
                first_buy_date TEXT NOT NULL,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS transactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                type TEXT NOT NULL CHECK (type IN ('buy', 'sell')),
                asset_code TEXT NOT NULL,
                shares REAL NOT NULL,
                price REAL NOT NULL,
                amount REAL NOT NULL,
                tx_date TEXT NOT NULL,
                note TEXT
            );
            CREATE TABLE IF NOT EXISTS fear_greed_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                score REAL NOT NULL,
                rating TEXT NOT NULL,
                snapshot_date TEXT NOT NULL,
                previous_close REAL,
                previous_1_week REAL,
                previous_1_month REAL,
                previous_1_year REAL,
                fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS cash_flows (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                flow_date TEXT NOT NULL,
                amount REAL NOT NULL,
                kind TEXT NOT NULL CHECK (kind IN ('deposit', 'withdraw', 'opening', 'adjust')),
                note TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS portfolio_snapshots (
                snap_date TEXT NOT NULL PRIMARY KEY,
                cash REAL NOT NULL,
                holdings_value REAL NOT NULL,
                total_value REAL NOT NULL,
                fear_score REAL,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS price_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_code TEXT NOT NULL,
                price REAL NOT NULL,
                price_date TEXT NOT NULL,
                nav_date TEXT,
                UNIQUE(asset_code, price_date)
            );
            CREATE TABLE IF NOT EXISTS leg_snapshots (
                snap_date TEXT NOT NULL,
                category TEXT NOT NULL,
                value REAL NOT NULL,
                drift_pp REAL NOT NULL,
                PRIMARY KEY (snap_date, category)
            );
            INSERT OR IGNORE INTO cash (id, balance) VALUES (1, 0);",
        )?;
        // 老库原地补列：`CREATE TABLE IF NOT EXISTS` 不会给已存在的表加列。
        // nav_date 缺省 NULL = 升级前的抓取记录，没有价值日可比，按「未更新」
        // 处理，等下一次刷价自然补齐。
        self.ensure_column("price_history", "nav_date", "TEXT")?;
        Ok(())
    }

    /// SQLite 没有 `ADD COLUMN IF NOT EXISTS`；照 `pragma_table_info` 判断后补列。
    fn ensure_column(&self, table: &str, column: &str, decl: &str) -> Result<()> {
        let exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |row| row.get(0),
        )?;
        if exists == 0 {
            self.conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
                [],
            )?;
        }
        Ok(())
    }

    /// C1 台账启用：首次打开（cash_flows 为空）时写入一条 opening 流水 =
    /// **期初总资产**（现金 + 持仓市值），作为 XIRR 的起点。
    ///
    /// 只写现金余额是不够的：台账启用前买入的持仓同样是已投入本金，漏掉会
    /// 把 XIRR 的本金基数压小，短窗口下放大成天文数字。历史不可重建，
    /// note 如实标注。新库余额与持仓都为 0 也写——标记台账启用日。
    /// CREATE TABLE IF NOT EXISTS 原地升级，用户已有数据零接触。
    fn ensure_cash_flow_opening(&self) -> Result<()> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM cash_flows", [], |row| row.get(0))?;
        if count > 0 {
            return self.repair_cash_flow_opening();
        }
        let balance = self.get_cash_balance()?;
        let holdings: f64 = self
            .list_positions()?
            .iter()
            .map(Position::market_value_or_cost)
            .sum();
        let today = Local::now().date_naive();
        self.add_cash_flow(
            today,
            balance + holdings,
            "opening",
            Some("台账启用：期初现金 + 持仓市值（此前历史不可重建）"),
        )?;
        Ok(())
    }

    /// 旧版期初只记了现金余额，漏掉当时已有的持仓。若期初与最早一张资产
    /// 快照同日，快照的总资产就是那天的期初总资产，可精确还原；同日其它
    /// 外部流水会单独计入 XIRR，需从快照里扣掉。
    ///
    /// 只在同日修正：快照日晚于期初日时，差额混着跟踪期收益，改期初等于
    /// 把收益挪进本金，宁可不动。修正幂等，金额已一致时不写库。
    fn repair_cash_flow_opening(&self) -> Result<()> {
        let series = self.portfolio_snapshot_series()?;
        let Some(&(snapshot_date, snapshot_total)) = series.first() else {
            return Ok(());
        };
        let flows = self.all_cash_flows()?;
        let Some(opening) = flows.first() else {
            return Ok(());
        };
        if opening.kind != "opening" || opening.flow_date != snapshot_date {
            return Ok(());
        }
        let same_day: f64 = flows
            .iter()
            .skip(1)
            .filter(|flow| flow.flow_date == snapshot_date)
            .map(|flow| flow.amount)
            .sum();
        let corrected = snapshot_total - same_day;
        if corrected <= 0.0 || (corrected - opening.amount).abs() < 0.005 {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE cash_flows SET amount = ?, note = ? WHERE id = ?",
            params![
                corrected,
                "期初修正：改为台账启用日的总资产（现金 + 持仓），按当日快照还原",
                opening.id
            ],
        )?;
        Ok(())
    }

    // ── Cash ──────────────────────────────────────

    pub fn get_cash_balance(&self) -> Result<f64> {
        let balance: f64 =
            self.conn
                .query_row("SELECT balance FROM cash WHERE id = 1", [], |row| {
                    row.get(0)
                })?;
        Ok(balance)
    }

    pub fn set_cash_balance(&self, amount: f64) -> Result<()> {
        if amount < 0.0 {
            anyhow::bail!("现金余额不能为负数: {}", amount);
        }
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.conn.execute(
            "UPDATE cash SET balance = ?, updated_at = ? WHERE id = 1",
            params![amount, now],
        )?;
        Ok(())
    }

    pub fn add_cash(&self, amount: f64) -> Result<f64> {
        if amount <= 0.0 {
            anyhow::bail!("增加现金金额必须为正数: {}", amount);
        }
        let balance = self.get_cash_balance()?;
        let new_balance = balance + amount;
        self.set_cash_balance(new_balance)?;
        Ok(new_balance)
    }

    // ── Cash Flows 台账（C1）─────────────────────

    /// 记一条外部现金流。买卖交易的现金影响走 transactions，不进此表。
    pub fn add_cash_flow(
        &self,
        date: chrono::NaiveDate,
        amount: f64,
        kind: &str,
        note: Option<&str>,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO cash_flows (flow_date, amount, kind, note) VALUES (?, ?, ?, ?)",
                params![date.format("%Y-%m-%d").to_string(), amount, kind, note],
            )
            .with_context(|| format!("写入现金流失败: {} {}", kind, amount))?;
        Ok(())
    }

    /// 最近 n 条流水，新→旧排序。
    pub fn list_cash_flows(&self, limit: i64) -> Result<Vec<CashFlow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_date, amount, kind, note FROM cash_flows
             ORDER BY id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![limit], Self::cash_flow_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// (id, flow_date, amount, kind, note) 列序 → CashFlow。
    fn cash_flow_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CashFlow> {
        let date_str: String = row.get(1)?;
        let date = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d").map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?;
        Ok(CashFlow {
            id: row.get(0)?,
            flow_date: date,
            amount: row.get(2)?,
            kind: row.get(3)?,
            note: row.get(4)?,
        })
    }

    // ── Portfolio Snapshots 每日总资产（C3）──────

    /// 当日总资产快照（upsert：同日多次运行取最后一次——"当日终态"语义，
    /// 回撤测量的标准口径）。不回填历史，自启用日起积累。
    /// fear_score 记当日决策分数（降级时即降级所用的分数）。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_portfolio_snapshot(
        &self,
        date: chrono::NaiveDate,
        cash: f64,
        holdings_value: f64,
        total_value: f64,
        fear_score: Option<f64>,
    ) -> Result<()> {
        write_portfolio_snapshot(
            &self.conn,
            &DailySnapshot {
                date,
                cash,
                holdings_value,
                total_value,
                fear_score,
            },
        )
    }

    /// 同一天的两种快照一次写入、一次提交。
    ///
    /// 报告路径原来分两次提交（`portfolio_snapshots` 与 `leg_snapshots`），
    /// 中间还夹一次 `portfolio_tracking_since` 读取。拆开提交除了在 HDD 上
    /// 多一次 fsync，更麻烦的是可能留下「资产快照今天有了、腿快照还是昨天」
    /// 的半日状态——「今日变化」读的就是这两张表。合并后，要么两张表一起
    /// 更新，要么都不动。
    ///
    /// 事务里只做写：`date` 传进来前已经算好，读档（tracking_since /
    /// previous_*）都放在提交之后，避免把全表查询圈进写事务。
    pub fn record_daily_snapshots(
        &self,
        snapshot: &DailySnapshot,
        legs: &[LegSnapshot],
    ) -> Result<()> {
        let tx = self
            .conn
            .unchecked_transaction()
            .with_context(|| "开启事务失败")?;
        write_portfolio_snapshot(&tx, snapshot)?;
        write_leg_snapshots(&tx, snapshot.date, legs)?;
        tx.commit().with_context(|| "提交事务失败")?;
        Ok(())
    }

    /// 资产曲线的追踪起点（最早快照日期）。表为空时返回 None。
    pub fn portfolio_tracking_since(&self) -> Result<Option<chrono::NaiveDate>> {
        let since: Option<String> = self
            .conn
            .query_row(
                "SELECT MIN(snap_date) FROM portfolio_snapshots",
                [],
                |row| row.get(0),
            )
            .unwrap_or(None);
        Ok(since.and_then(|s| chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok()))
    }

    /// 全部外部现金流（升序），XIRR 的输入。
    pub fn all_cash_flows(&self) -> Result<Vec<CashFlow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_date, amount, kind, note FROM cash_flows ORDER BY flow_date, id",
        )?;
        let rows = stmt.query_map([], Self::cash_flow_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 每日总资产序列（snap_date 升序, total_value）——实际回撤的输入。
    pub fn portfolio_snapshot_series(&self) -> Result<Vec<(chrono::NaiveDate, f64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT snap_date, total_value FROM portfolio_snapshots ORDER BY snap_date")?;
        let rows = stmt.query_map([], |row| {
            let date_str: String = row.get(0)?;
            let date = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d").map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok((date, row.get::<_, f64>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 写入某日的腿快照（同日重跑覆盖，与总资产快照同语义）。
    /// 空 `rows` 时什么都不做——没有持仓的账户没有腿，不该留下空行。
    pub fn upsert_leg_snapshots(
        &self,
        date: chrono::NaiveDate,
        rows: &[LegSnapshot],
    ) -> Result<()> {
        write_leg_snapshots(&self.conn, date, rows)
    }

    /// 严格早于 `before` 的最近一份腿快照（报告在写今日快照之后才查询，
    /// 用 `<` 才不会把今天刚写入的行当成「上一次」）。
    pub fn previous_leg_snapshots(
        &self,
        before: chrono::NaiveDate,
    ) -> Result<Option<(chrono::NaiveDate, Vec<LegSnapshot>)>> {
        let before = before.format("%Y-%m-%d").to_string();
        let date: Option<String> = self
            .conn
            .query_row(
                "SELECT MAX(snap_date) FROM leg_snapshots WHERE snap_date < ?",
                params![before],
                |row| row.get(0),
            )
            .unwrap_or(None);
        let Some(date) = date else {
            return Ok(None);
        };
        let snap_date =
            chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").context("腿快照日期无法解析")?;
        let mut stmt = self.conn.prepare(
            "SELECT category, value, drift_pp FROM leg_snapshots
             WHERE snap_date = ? ORDER BY category",
        )?;
        let rows = stmt.query_map(params![date], |row| {
            Ok(LegSnapshot {
                category: row.get(0)?,
                value: row.get(1)?,
                drift_pp: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(Some((snap_date, out)))
    }

    /// 严格早于 `before` 的最近一份总资产快照。今日快照已先写入，故用 `<`。
    pub fn previous_portfolio_snapshot(
        &self,
        before: chrono::NaiveDate,
    ) -> Result<Option<PortfolioSnapshotRow>> {
        let before = before.format("%Y-%m-%d").to_string();
        let mut stmt = self.conn.prepare(
            "SELECT snap_date, cash, holdings_value, total_value
             FROM portfolio_snapshots WHERE snap_date < ?
             ORDER BY snap_date DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![before])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let date_str: String = row.get(0)?;
        let date = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d")
            .context("总资产快照日期无法解析")?;
        Ok(Some(PortfolioSnapshotRow {
            date,
            cash: row.get(1)?,
            holdings_value: row.get(2)?,
            total_value: row.get(3)?,
        }))
    }

    /// 某标的最新 `limit` 条价格记录（抓取日降序），含价值日。
    ///
    /// 返回 `(抓取日, 价格, 价值日)`：价值日 `None` 表示升级前的老记录或
    /// 没有净值日的行情，调用方不得据此判断「今天更新过」。
    pub fn recent_price_rows(
        &self,
        code: &str,
        limit: i64,
    ) -> Result<Vec<(chrono::NaiveDate, f64, Option<chrono::NaiveDate>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT price_date, price, nav_date FROM price_history
             WHERE asset_code = ? ORDER BY price_date DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![code, limit], |row| {
            let date: String = row.get(0)?;
            let nav: Option<String> = row.get(2)?;
            Ok((date, row.get::<_, f64>(1)?, nav))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (date, price, nav) = row?;
            let date = chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                .context("价格历史日期无法解析")?;
            let nav = nav
                .map(|text| {
                    chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d")
                        .context("价格历史价值日无法解析")
                })
                .transpose()?;
            out.push((date, price, nav));
        }
        Ok(out)
    }

    /// 某标的价格历史的 (最早日, 最新日)。无记录返回 None——C4 就绪进度用。
    /// MIN/MAX 在零行时返回 NULL（聚合恒有一行），故列按可空读取。
    pub fn price_history_span(
        &self,
        code: &str,
    ) -> Result<Option<(chrono::NaiveDate, chrono::NaiveDate)>> {
        let row: (Option<String>, Option<String>) = self
            .conn
            .query_row(
                "SELECT MIN(price_date), MAX(price_date) FROM price_history WHERE asset_code = ?",
                params![code],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or((None, None));
        Ok(match row {
            (Some(min), Some(max)) => {
                match (
                    chrono::NaiveDate::parse_from_str(&min, "%Y-%m-%d"),
                    chrono::NaiveDate::parse_from_str(&max, "%Y-%m-%d"),
                ) {
                    (Ok(lo), Ok(hi)) => Some((lo, hi)),
                    _ => None,
                }
            }
            _ => None,
        })
    }

    // ── Positions ─────────────────────────────────

    pub fn add_position(&self, code: &str, name: &str, category: &str) -> Result<()> {
        let today = Local::now().format("%Y-%m-%d").to_string();
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.conn.execute(
            "INSERT INTO positions (asset_code, asset_name, category, shares, cost_price, first_buy_date, updated_at)
             VALUES (?, ?, ?, 0, 0, ?, ?)",
            params![code, name, category, today, now],
        ).with_context(|| format!("新增资产失败，代码 {} 可能已存在", code))?;
        Ok(())
    }

    pub fn list_positions(&self) -> Result<Vec<Position>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, asset_code, asset_name, category, shares, cost_price, current_price, first_buy_date, updated_at
             FROM positions ORDER BY category, asset_code",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Position {
                id: row.get(0)?,
                asset_code: row.get(1)?,
                asset_name: row.get(2)?,
                category: row.get(3)?,
                shares: row.get(4)?,
                cost_price: row.get(5)?,
                current_price: row.get(6)?,
                first_buy_date: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        let mut positions = Vec::new();
        for row in rows {
            positions.push(row?);
        }
        Ok(positions)
    }

    pub fn get_position(&self, code: &str) -> Result<Option<Position>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, asset_code, asset_name, category, shares, cost_price, current_price, first_buy_date, updated_at
             FROM positions WHERE asset_code = ?",
        )?;
        let mut rows = stmt.query_map([code], |row| {
            Ok(Position {
                id: row.get(0)?,
                asset_code: row.get(1)?,
                asset_name: row.get(2)?,
                category: row.get(3)?,
                shares: row.get(4)?,
                cost_price: row.get(5)?,
                current_price: row.get(6)?,
                first_buy_date: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// 记一笔买入。
    ///
    /// `on` 是这笔交易**实际发生**的日期，不是录入日期：场外基金 T+1 才出
    /// 确认份额，用户几乎不可能当天记完。传 `None` 表示「就是现在」。
    /// 交易日期同时决定 `first_buy_date` 与 `transactions.tx_date`——最短
    /// 持有期、费用估算、XIRR 现金流日都从这里读，晚一天记账会连带错一天。
    pub fn buy_position(
        &self,
        code: &str,
        shares: f64,
        price: f64,
        note: Option<&str>,
        on: Option<chrono::NaiveDate>,
    ) -> Result<()> {
        if shares <= 0.0 {
            anyhow::bail!("买入份额必须为正数");
        }
        if price <= 0.0 {
            anyhow::bail!("买入价格必须为正数");
        }

        let pos = self
            .get_position(code)?
            .with_context(|| format!("未找到资产: {}", code))?;

        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let trade_date = resolve_trade_date(on)?;
        let amount = shares * price;

        let balance = self.get_cash_balance()?;
        if balance < amount {
            anyhow::bail!("现金余额不足: 当前 ¥{:.2}, 需要 ¥{:.2}", balance, amount);
        }

        let old_total = pos.shares * pos.cost_price;
        let new_shares = pos.shares + shares;
        let new_cost_price = if new_shares > 0.0 {
            (old_total + amount) / new_shares
        } else {
            price
        };

        // 建仓日期取更早的那个：补录一笔更早的买入时，仓位实际是从那天
        // 开始的。若只认「首次写入时间」，补录会把已持有天数算短，卖出时
        // 的赎回费档位与最短持有期检查都会跟着错。
        let first_buy_date =
            if pos.shares == 0.0 || trade_date.as_str() < pos.first_buy_date.as_str() {
                trade_date.clone()
            } else {
                pos.first_buy_date.clone()
            };

        let tx = self
            .conn
            .unchecked_transaction()
            .with_context(|| "开启事务失败")?;

        tx.execute(
            "UPDATE positions SET shares = ?, cost_price = ?, current_price = ?, first_buy_date = ?, updated_at = ? WHERE asset_code = ?",
            params![new_shares, new_cost_price, price, first_buy_date, now, code],
        )?;

        tx.execute(
            "UPDATE cash SET balance = ?, updated_at = ? WHERE id = 1",
            params![balance - amount, now],
        )?;

        tx.execute(
            // note 只由 GUI 冷静期护栏写入（计划外冷静：/过热冷静：前缀）；
            // CLI 记买入传 None，保持既有行为不变。
            "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date, note) VALUES ('buy', ?, ?, ?, ?, ?, ?)",
            params![code, shares, price, amount, trade_date, note],
        )?;

        tx.commit().with_context(|| "提交事务失败")?;

        Ok(())
    }

    /// 记一笔卖出。`on` 口径同 [`Database::buy_position`]：交易实际发生日，
    /// 而非录入日。卖出日不得早于建仓日，否则持有天数会变成负数。
    pub fn sell_position(
        &self,
        code: &str,
        shares: f64,
        price: f64,
        on: Option<chrono::NaiveDate>,
    ) -> Result<()> {
        if shares <= 0.0 {
            anyhow::bail!("卖出份额必须为正数");
        }
        if price <= 0.0 {
            anyhow::bail!("卖出价格必须为正数");
        }

        let pos = self
            .get_position(code)?
            .with_context(|| format!("未找到资产: {}", code))?;

        if shares > pos.shares + 1e-6 {
            anyhow::bail!(
                "卖出份额超出持有量: 持有 {:.2}, 欲卖 {:.2}",
                pos.shares,
                shares
            );
        }

        let actual_shares = shares.min(pos.shares); // 防止浮点误差
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let trade_date = resolve_trade_date(on)?;
        if trade_date.as_str() < pos.first_buy_date.as_str() {
            anyhow::bail!(
                "卖出日期 {} 早于建仓日 {}：持有天数会是负数",
                trade_date,
                pos.first_buy_date
            );
        }
        let amount = actual_shares * price;
        let new_shares = pos.shares - actual_shares;

        let balance = self.get_cash_balance()?;

        let tx = self
            .conn
            .unchecked_transaction()
            .with_context(|| "开启事务失败")?;

        tx.execute(
            "UPDATE positions SET shares = ?, current_price = ?, updated_at = ? WHERE asset_code = ?",
            params![new_shares, price, now, code],
        )?;

        tx.execute(
            "UPDATE cash SET balance = ?, updated_at = ? WHERE id = 1",
            params![balance + amount, now],
        )?;

        tx.execute(
            "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date) VALUES ('sell', ?, ?, ?, ?, ?)",
            params![code, actual_shares, price, amount, trade_date],
        )?;

        tx.commit().with_context(|| "提交事务失败")?;

        Ok(())
    }

    /// 写入价格。`as_of` 是价格对应的价值日（基金净值日/估值日）；None 表示
    /// **拿不到价值日**（手动价、JSONP 兜底），落库为 NULL，报告按「价格
    /// 未更新」处理。实时行情（美股/ETF）由调用方显式传 `Some(今天)`。
    ///
    /// `price_date` 仍是**抓取日**（同日重跑覆盖），`nav_date` 才是**价值日**：
    /// QDII 净值滞后 2–4 天是常态，若把净值日当抓取日，同一天会出现「报告说
    /// 今天跌了、analyze 说净值未更新」两个说法。两列分开后，历史仍是一份
    /// 逐日抓取记录，变化行按 `nav_date` 判断新鲜度。
    pub fn update_price(
        &self,
        code: &str,
        price: f64,
        as_of: Option<chrono::NaiveDate>,
    ) -> Result<()> {
        write_price(&self.conn, code, price, as_of)
    }

    /// 批量写入价格：整批一个事务、只提交一次。
    ///
    /// `mns update-prices` 一次刷新多只基金，逐条写会为每只提交两次
    /// （positions 与 price_history 各一次），HDD 上每次提交都是一次
    /// fsync。整批提交把 `2 × 资产数` 次降到 1 次；任何一只失败都整体
    /// 回滚，不会留下「前几只价格更新了、后几只还是旧价」的中间态。
    ///
    /// 每条的写入口径与 [`Database::update_price`] 完全一致（两者共用
    /// `write_price` 里的同一段 SQL）。参数是 `(代码, 价格, 价值日)`；
    /// 网络抓价必须在调用**之前**完成，不要把 HTTP 等待圈进事务。
    pub fn update_prices(&self, updates: &[(&str, f64, Option<chrono::NaiveDate>)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .with_context(|| "开启事务失败")?;
        for (code, price, as_of) in updates {
            write_price(&tx, code, *price, *as_of)?;
        }
        tx.commit().with_context(|| "提交事务失败")?;
        Ok(())
    }

    pub fn remove_position(&self, code: &str) -> Result<()> {
        let rows = self
            .conn
            .execute("DELETE FROM positions WHERE asset_code = ?", params![code])?;
        if rows == 0 {
            anyhow::bail!("未找到资产: {}", code);
        }
        println!("已删除资产: {}", code);
        Ok(())
    }

    // ── Transactions ──────────────────────────────

    pub fn list_transactions(&self, limit: i64) -> Result<Vec<Transaction>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, type, asset_code, shares, price, amount, tx_date, note
             FROM transactions ORDER BY id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map([limit], transaction_from_row)?;
        let mut txs = Vec::new();
        for row in rows {
            txs.push(row?);
        }
        Ok(txs)
    }

    /// 读取 `from`（含，`YYYY-MM-DD`）之后的所有交易，按日期升序。
    ///
    /// 纪律复盘要按年统计「今年操作了几次」，`list_transactions` 的 limit
    /// 是行数，取 12 条只够看最近记录，会把全年笔数算少。这里不设上限，
    /// 也不改动 `list_transactions` 的语义——总览页的活动卡依赖那 12 条。
    pub fn list_transactions_since(&self, from: &str) -> Result<Vec<Transaction>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, type, asset_code, shares, price, amount, tx_date, note
             FROM transactions WHERE tx_date >= ? ORDER BY tx_date ASC, id ASC",
        )?;
        let rows = stmt.query_map([from], transaction_from_row)?;
        let mut txs = Vec::new();
        for row in rows {
            txs.push(row?);
        }
        Ok(txs)
    }

    /// 读取最近 `days` 天的恐贪快照 (日期, 分数)，按日期**升序**。
    ///
    /// 供 `signal::compute` 做平滑与区间确认；同一天只保留最新一条
    /// （写入端已按天 upsert）。
    pub fn recent_fear_greed_scores(&self, days: i64) -> Result<Vec<(chrono::NaiveDate, f64)>> {
        let cutoff = (Local::now().date_naive() - chrono::Duration::days(days.max(1)))
            .format("%Y-%m-%d")
            .to_string();
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_date, score FROM fear_greed_snapshots
             WHERE snapshot_date > ? ORDER BY snapshot_date ASC",
        )?;
        let rows = stmt.query_map(params![cutoff], |row| {
            let date_str: String = row.get(0)?;
            let date = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d").map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            let score: f64 = row.get(1)?;
            Ok((date, score))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 最新一条恐贪快照（含展示字段），供 CNN 获取失败时降级回退（W4）。
    pub fn latest_fear_greed_snapshot(&self) -> Result<Option<FearGreedSnapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_date, score, rating, previous_close, previous_1_week,
                    previous_1_month, previous_1_year
             FROM fear_greed_snapshots
             ORDER BY snapshot_date DESC, id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![], |row| {
            let date_str: String = row.get(0)?;
            let date = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d").map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok(FearGreedSnapshot {
                date,
                score: row.get(1)?,
                previous_close: row.get(3)?,
                previous_1_week: row.get(4)?,
                previous_1_month: row.get(5)?,
                previous_1_year: row.get(6)?,
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    // ── Fear & Greed Snapshots ────────────────────

    pub fn save_fear_greed_snapshot(
        &self,
        score: f64,
        rating: &str,
        previous_close: Option<f64>,
        previous_1_week: Option<f64>,
        previous_1_month: Option<f64>,
        previous_1_year: Option<f64>,
    ) -> Result<()> {
        let today = Local::now().format("%Y-%m-%d").to_string();
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        // 同一天只保留最新快照：先删除当天已有记录，再插入
        self.conn.execute(
            "DELETE FROM fear_greed_snapshots WHERE snapshot_date = ?",
            params![today],
        )?;
        self.conn.execute(
            "INSERT INTO fear_greed_snapshots (score, rating, snapshot_date, previous_close, previous_1_week, previous_1_month, previous_1_year, fetched_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![score, rating, today, previous_close, previous_1_week, previous_1_month, previous_1_year, now],
        )?;
        Ok(())
    }
}

/// `transactions` 的行映射，`list_transactions*` 共用，避免两处列序漂移。
fn transaction_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Transaction> {
    Ok(Transaction {
        id: row.get(0)?,
        tx_type: row.get(1)?,
        asset_code: row.get(2)?,
        shares: row.get(3)?,
        price: row.get(4)?,
        amount: row.get(5)?,
        tx_date: row.get(6)?,
        note: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn seeded() -> Database {
        let db = Database {
            conn: Connection::open_in_memory().expect("in-memory db"),
        };
        db.init_tables().expect("schema");
        for (date, note) in [
            ("2025-12-31", Some("计划外冷静：去年")),
            ("2026-01-05", Some("计划外冷静：追高")),
            ("2026-03-09", Some("过热冷静：按计划分两批")),
            ("2026-03-09", None),
            ("2026-11-11", None),
        ] {
            db.conn
                .execute(
                    "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date, note)
                     VALUES ('buy', '007605', 1.0, 1.0, 1.0, ?, ?)",
                    params![date, note],
                )
                .expect("insert");
        }
        db
    }

    #[test]
    fn 按起始日期查询不设行数上限且保留备注() {
        let txs = seeded().list_transactions_since("2026-01-01").unwrap();
        // 2025 的记录被挡掉，2026 的 4 笔全部返回（远少于 list_transactions
        // 常见的 10/12 条窗口也不会被截断）。
        assert_eq!(txs.len(), 4);
        assert!(txs.iter().all(|t| t.tx_date.as_str() >= "2026-01-01"));
        assert_eq!(
            txs[0].note.as_deref(),
            Some("计划外冷静：追高"),
            "日期升序时第一条应是新年最早的一笔"
        );
        assert_eq!(txs[3].note, None, "空备注不能被写坏");
        assert_eq!(txs[3].tx_date, "2026-11-11");
    }

    #[test]
    fn 纪律复盘能从数据库流水直接分桶() {
        let txs = seeded().list_transactions_since("2026-01-01").unwrap();
        let review = crate::discipline::review(
            2026,
            10,
            20,
            txs.into_iter().filter_map(|t| {
                NaiveDate::parse_from_str(&t.tx_date, "%Y-%m-%d")
                    .ok()
                    .map(|d| (d, t.note))
            }),
        );
        assert_eq!(review.total, 4);
        assert_eq!(review.out_of_plan, 1);
        assert_eq!(review.hot_calm, 1);
        assert_eq!(review.unmarked, 2);
        assert_eq!(review.last_trade, NaiveDate::from_ymd_opt(2026, 11, 11));
    }

    /// 文件库的测试脚手架：`open()` 绑定真实账户路径，测试必须落临时目录
    /// （与 `butler::store` 的测试同一约定）。
    fn scratch_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mns-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir.join("mns.db")
    }

    #[test]
    fn 可写连接打开后库处于_wal模式() {
        let path = scratch_db("wal");
        let db = Database::open_at(&path).expect("打开临时库");
        let mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("读 journal_mode");
        assert_eq!(mode.to_lowercase(), "wal", "journal_mode 应为 WAL");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn 只读连接能读但不能写() {
        let path = scratch_db("readonly");
        let db = Database::open_at(&path).expect("先建库");
        db.conn
            .execute(
                "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date)
                 VALUES ('buy', '007605', 1.0, 1.0, 1.0, '2026-11-19')",
                [],
            )
            .expect("可写连接插入");

        // 干净关闭（drop 即 checkpoint + 删 -wal/-shm）之后只读打开仍可读。
        drop(db);
        let reader = Database::open_read_only_at(&path).expect("只读打开");
        let count: i64 = reader
            .conn
            .query_row("SELECT COUNT(*) FROM transactions", [], |row| row.get(0))
            .expect("只读查询");
        assert_eq!(count, 1);
        let denied = reader.conn.execute(
            "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date)
             VALUES ('buy', '007605', 1.0, 1.0, 1.0, '2026-11-20')",
            [],
        );
        assert!(denied.is_err(), "只读连接必须拒绝写入");
        drop(reader);

        // 库不存在时只读打开失败：调用方按「暂无账本」处理，而不是拿到空库。
        // 错误必须是给用户看的（先 mns init），不能是事务层的裸 SQL 错误。
        let missing = scratch_db("missing");
        let error = match Database::open_read_only_at(&missing) {
            Ok(_) => panic!("库不存在应失败，却拿到了连接"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("mns init"),
            "错误应指向初始化命令，实际: {error}"
        );

        // 库文件存在但从未初始化（0 字节）：同样应是「先 mns init」，而不是
        // 后续查询抛 `no such table: positions`。
        let empty = scratch_db("empty");
        std::fs::write(&empty, b"").expect("建空文件");
        let error = match Database::open_read_only_at(&empty) {
            Ok(_) => panic!("空库应失败，却拿到了连接"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("mns init"),
            "空库错误应指向初始化命令，实际: {error}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn seeded_price_db(name: &str) -> (Database, std::path::PathBuf) {
        let path = scratch_db(name);
        let db = Database::open_at(&path).expect("打开临时库");
        for (code, price) in [("018966", 1.0), ("539001", 1.0)] {
            db.conn
                .execute(
                    "INSERT INTO positions
                        (asset_code, asset_name, category, shares, cost_price, current_price, first_buy_date)
                     VALUES (?, ?, 'us_stocks', 10.0, 1.0, ?, '2026-11-01')",
                    params![code, code, price],
                )
                .expect("insert position");
        }
        (db, path)
    }

    fn price_of(db: &Database, code: &str) -> f64 {
        db.conn
            .query_row(
                "SELECT current_price FROM positions WHERE asset_code = ?",
                params![code],
                |row| row.get(0),
            )
            .expect("读现价")
    }

    #[test]
    fn 批量写价一次提交且失败整批回滚() {
        let (db, path) = seeded_price_db("batch");
        let today = Local::now().date_naive();

        db.update_prices(&[("018966", 2.0, Some(today)), ("539001", 3.0, Some(today))])
            .expect("批量写价");
        assert!((price_of(&db, "018966") - 2.0).abs() < 1e-9);
        assert!((price_of(&db, "539001") - 3.0).abs() < 1e-9);

        // 第二只不存在：整批回滚。第一只不能停在 9.0，price_history 也不能
        // 留下这一轮的记录——否则就是「价格更新了、另一只没更新」的中间态。
        let error = db
            .update_prices(&[("018966", 9.0, Some(today)), ("999999", 9.0, Some(today))])
            .expect_err("未知代码应报错");
        assert!(error.to_string().contains("未找到资产"), "实际: {error}");
        assert!(
            (price_of(&db, "018966") - 2.0).abs() < 1e-9,
            "回滚后应保持原价"
        );
        let recorded: f64 = db
            .conn
            .query_row(
                "SELECT price FROM price_history WHERE asset_code = '018966' AND price_date = ?",
                params![today.format("%Y-%m-%d").to_string()],
                |row| row.get(0),
            )
            .expect("读价格历史");
        assert!(
            (recorded - 2.0).abs() < 1e-9,
            "回滚后历史价应保持 2.0，实际 {recorded}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn 空批次不写库也不报错() {
        let (db, path) = seeded_price_db("empty-batch");
        db.update_prices(&[]).expect("空批次直接返回");
        assert!((price_of(&db, "018966") - 1.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// P1 前置的并发契约：WAL 下「butlerd 正在读、GUI/CLI 正在写」不互相
    /// 报错。读方持续读，写方连续插入，双方都必须成功——这正是分期计划里
    /// 「GUI/CLI 写入时 butlerd 正在算 facts」并发测试的库层等价（SQLite
    /// 对同进程多连接与多进程采用同一套文件锁语义）。
    #[test]
    fn 写入进行中读取不报_busy() {
        let path = scratch_db("concurrent");
        let writer = Database::open_at(&path).expect("可写连接");
        writer
            .conn
            .execute(
                "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date)
                 VALUES ('buy', '007605', 1.0, 1.0, 1.0, '2026-11-19')",
                [],
            )
            .expect("写入第一批");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let start = barrier.clone();
        let read_path = path.clone();
        let reader_handle = std::thread::spawn(move || {
            let conn = Connection::open_with_flags(
                &read_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .expect("读者连接");
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            start.wait();
            for _ in 0..50 {
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM transactions", [], |row| row.get(0))
                    .expect("读取不得因并发写入报错");
                assert!(count >= 1);
            }
        });

        barrier.wait();
        for round in 0..50 {
            writer
                .conn
                .execute(
                    "INSERT INTO transactions (type, asset_code, shares, price, amount, tx_date)
                     VALUES ('buy', '007605', 1.0, 1.0, 1.0, '2026-11-20')",
                    [],
                )
                .unwrap_or_else(|error| panic!("第 {round} 轮写入不得因并发读取报错：{error}"));
        }
        reader_handle.join().expect("读者线程退出");
        drop(writer);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn memory_db() -> Database {
        let db = Database {
            conn: Connection::open_in_memory().expect("in-memory db"),
        };
        db.init_tables().expect("schema");
        db
    }

    #[test]
    fn 买入按指定日期落库并回退建仓日() {
        let db = memory_db();
        db.add_position("007605", "纳指联接", "us_stocks")
            .expect("标的");
        db.set_cash_balance(10_000.0).expect("现金");

        let past = NaiveDate::from_ymd_opt(2026, 11, 20).expect("日期");
        db.buy_position("007605", 100.0, 1.2, None, Some(past))
            .expect("买入");

        let tx_date: String = db
            .conn
            .query_row(
                "SELECT tx_date FROM transactions ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("流水");
        assert_eq!(tx_date, "2026-11-20", "流水日期应取交易发生日");

        let first_buy: String = db
            .conn
            .query_row(
                "SELECT first_buy_date FROM positions WHERE asset_code = '007605'",
                [],
                |row| row.get(0),
            )
            .expect("持仓");
        assert_eq!(
            first_buy, "2026-11-20",
            "建仓日应回退到补录的成交日，否则持有天数会算短"
        );
    }

    #[test]
    fn 未来的交易日期被拒绝() {
        let db = memory_db();
        db.add_position("007605", "纳指联接", "us_stocks")
            .expect("标的");
        db.set_cash_balance(10_000.0).expect("现金");

        let future = Local::now().date_naive() + chrono::Duration::days(1);
        let error = db
            .buy_position("007605", 10.0, 1.0, None, Some(future))
            .expect_err("未来日期必须被拒");
        assert!(
            error.to_string().contains("不能记录尚未发生的交易"),
            "{error}"
        );
    }

    #[test]
    fn 卖出日期早于建仓日被拒绝() {
        let db = memory_db();
        db.add_position("007605", "纳指联接", "us_stocks")
            .expect("标的");
        db.set_cash_balance(10_000.0).expect("现金");

        let bought = NaiveDate::from_ymd_opt(2026, 11, 20).expect("日期");
        db.buy_position("007605", 100.0, 1.2, None, Some(bought))
            .expect("买入");

        let too_early = NaiveDate::from_ymd_opt(2026, 11, 10).expect("日期");
        let error = db
            .sell_position("007605", 10.0, 1.3, Some(too_early))
            .expect_err("早于建仓日的卖出会算出负持有天数");
        assert!(error.to_string().contains("早于建仓日"), "{error}");
    }

    #[test]
    fn 期初流水包含台账启用前的持仓市值() {
        let db = memory_db();
        db.set_cash_balance(2919.40).expect("现金余额");
        db.conn
            .execute(
                "INSERT INTO positions
                 (asset_code, asset_name, category, shares, cost_price, current_price, first_buy_date)
                 VALUES ('007605', '嘉实', 'A股', 1000.0, 1.0, 2.0, '2026-07-16')",
                [],
            )
            .expect("既有持仓");

        db.ensure_cash_flow_opening().expect("期初流水");
        let flows = db.all_cash_flows().expect("读台账");
        assert_eq!(flows.len(), 1);
        assert!((flows[0].amount - 4919.40).abs() < 0.01);
        assert_eq!(flows[0].kind, "opening");
    }

    #[test]
    fn 旧版现金期初按同日快照修正为总资产且幂等() {
        let db = memory_db();
        let day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("日期");
        db.add_cash_flow(day, 2919.40, "opening", Some("台账启用"))
            .expect("旧版期初");
        db.upsert_portfolio_snapshot(day, 2919.40, 6822.10, 9741.50, None)
            .expect("同日快照");

        db.ensure_cash_flow_opening().expect("首次修正");
        let first = db.all_cash_flows().expect("读台账")[0].amount;
        assert!((first - 9741.50).abs() < 0.01);

        db.ensure_cash_flow_opening().expect("再次打开");
        let again = db.all_cash_flows().expect("读台账")[0].amount;
        assert!((again - 9741.50).abs() < 0.01, "修正必须幂等");
    }

    #[test]
    fn 快照日晚于期初时不做期初修正() {
        let db = memory_db();
        let opening_day = NaiveDate::from_ymd_opt(2026, 11, 1).expect("日期");
        let snapshot_day = NaiveDate::from_ymd_opt(2026, 11, 8).expect("日期");
        db.add_cash_flow(opening_day, 2919.40, "opening", Some("台账启用"))
            .expect("期初");
        db.upsert_portfolio_snapshot(snapshot_day, 2919.40, 6822.10, 9800.0, None)
            .expect("快照");

        db.ensure_cash_flow_opening().expect("打开");
        let amount = db.all_cash_flows().expect("读台账")[0].amount;
        assert!(
            (amount - 2919.40).abs() < 0.01,
            "跨日差额混着收益，不能当成期初本金"
        );
    }

    #[test]
    fn 今日变化只取严格早于今天的快照() {
        // 同日重跑时今日快照已经写入，若用 <= 会拿今天比自己，永远 0。
        let db = memory_db();
        let yesterday = NaiveDate::from_ymd_opt(2026, 12, 7).expect("日期");
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).expect("日期");
        db.upsert_portfolio_snapshot(yesterday, 2_000.0, 7_500.0, 9_500.0, None)
            .expect("昨日");
        db.upsert_portfolio_snapshot(today, 2_660.60, 7_031.26, 9_691.86, None)
            .expect("今日");

        let prev = db
            .previous_portfolio_snapshot(today)
            .expect("读快照")
            .expect("应有昨日快照");
        assert_eq!(prev.date, yesterday);
        assert!((prev.total_value - 9_500.0).abs() < 1e-9);
        assert!(
            db.previous_portfolio_snapshot(yesterday).unwrap().is_none(),
            "早于最早快照时应返回 None，而不是拿当日顶替"
        );

        db.upsert_leg_snapshots(
            yesterday,
            &[LegSnapshot {
                category: "us_stocks".into(),
                value: 3_000.0,
                drift_pp: -5.6,
            }],
        )
        .expect("昨日腿");
        db.upsert_leg_snapshots(
            today,
            &[LegSnapshot {
                category: "us_stocks".into(),
                value: 3_050.0,
                drift_pp: -6.8,
            }],
        )
        .expect("今日腿");
        let (date, rows) = db
            .previous_leg_snapshots(today)
            .expect("读腿快照")
            .expect("应有昨日腿");
        assert_eq!(date, yesterday);
        assert_eq!(rows.len(), 1);
        assert!((rows[0].drift_pp - (-5.6)).abs() < 1e-9);
    }

    #[test]
    fn 两种快照同一天一次写入且同日重跑覆盖() {
        let db = memory_db();
        let day = NaiveDate::from_ymd_opt(2026, 12, 8).expect("日期");
        let legs = vec![LegSnapshot {
            category: "us_stocks".into(),
            value: 3_050.0,
            drift_pp: -6.8,
        }];

        db.record_daily_snapshots(
            &DailySnapshot {
                date: day,
                cash: 2_660.60,
                holdings_value: 7_031.26,
                total_value: 9_691.86,
                fear_score: Some(35.7),
            },
            &legs,
        )
        .expect("写入两种快照");

        let snap = db.previous_portfolio_snapshot(day).unwrap();
        // previous_* 是「严格早于」，读不到当天——直接数行数确认落库。
        assert!(snap.is_none());
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM portfolio_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM leg_snapshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        // 同日重跑：覆盖而非追加，两张表各一行。
        db.record_daily_snapshots(
            &DailySnapshot {
                date: day,
                cash: 2_660.60,
                holdings_value: 7_040.00,
                total_value: 9_700.60,
                fear_score: Some(35.7),
            },
            &[LegSnapshot {
                category: "us_stocks".into(),
                value: 3_060.0,
                drift_pp: -6.7,
            }],
        )
        .expect("同日重跑");
        let total: f64 = db
            .conn
            .query_row(
                "SELECT total_value FROM portfolio_snapshots WHERE snap_date = ?",
                params![day.format("%Y-%m-%d").to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!((total - 9_700.60).abs() < 1e-9, "同日重跑应覆盖资产快照");
        let drift: f64 = db
            .conn
            .query_row(
                "SELECT drift_pp FROM leg_snapshots WHERE snap_date = ?",
                params![day.format("%Y-%m-%d").to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!((drift - (-6.7)).abs() < 1e-9, "同日重跑应覆盖腿快照");
    }

    #[test]
    fn 腿快照写失败时资产快照一起回滚() {
        // 「要么两张表一起更新，要么都不动」：把 leg_snapshots 删掉制造
        // 第二段写入失败，资产快照不能单独留下——否则今日变化会拿今天的
        // 资产对昨天的腿。
        let db = memory_db();
        db.conn
            .execute_batch("DROP TABLE leg_snapshots")
            .expect("制造失败");
        let day = NaiveDate::from_ymd_opt(2026, 12, 8).expect("日期");
        let error = db
            .record_daily_snapshots(
                &DailySnapshot {
                    date: day,
                    cash: 2_660.60,
                    holdings_value: 7_031.26,
                    total_value: 9_691.86,
                    fear_score: Some(35.7),
                },
                &[LegSnapshot {
                    category: "us_stocks".into(),
                    value: 3_050.0,
                    drift_pp: -6.8,
                }],
            )
            .expect_err("腿快照表缺失应报错");
        assert!(error.to_string().contains("leg_snapshots"), "实际: {error}");
        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM portfolio_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "腿快照失败时资产快照必须一起回滚");
    }

    #[test]
    fn 价格历史分开记抓取日与净值日() {
        // QDII 净值滞后是常态：12-08 抓到的净值日可能是 12-04。
        // 抓取日记 price_date（同日覆盖），净值日记 nav_date（判新鲜度用）。
        let db = memory_db();
        db.add_position("018966", "纳指联接", "us_stocks")
            .expect("建仓");
        let today = Local::now().date_naive();
        let nav_day = NaiveDate::from_ymd_opt(2026, 12, 4).expect("日期");

        db.update_price("018966", 1.53, Some(nav_day))
            .expect("最新净值");
        db.update_price("018966", 1.53, Some(nav_day))
            .expect("同日重复抓取");

        let rows = db.recent_price_rows("018966", 2).expect("读历史");
        assert_eq!(rows.len(), 1, "同一天抓取只能有一行");
        assert_eq!(rows[0].0, today, "price_date 记抓取日");
        assert_eq!(rows[0].2, Some(nav_day), "nav_date 记净值日");
        assert_ne!(rows[0].2, Some(today), "净值日不得被换成抓取日");

        // 实时行情（美股/ETF）没有净值日：调用方显式传 Some(today)，
        // 让价值日等于抓取日。
        db.add_position("AAPL", "苹果", "us_stocks").expect("美股");
        db.update_price("AAPL", 210.0, Some(today)).expect("实时价");
        let rows = db.recent_price_rows("AAPL", 1).expect("读最新");
        assert_eq!(rows[0].2, Some(today));

        // 拿不到价值日（手动价 / JSONP 兜底）→ NULL，按「未更新」处理。
        // 绝不能落成今天，否则滞后净值会重新冒充今日涨跌。
        db.add_position("MSFT", "微软", "us_stocks").expect("美股");
        db.update_price("MSFT", 420.0, None).expect("未知价值日");
        let rows = db.recent_price_rows("MSFT", 1).expect("读最新");
        assert_eq!(rows[0].0, today, "抓取日照记");
        assert_eq!(rows[0].2, None, "未知价值日必须留 NULL");

        // 升级前的老记录没有 nav_date：按「未更新」处理，不拿抓取日冒充。
        db.conn
            .execute(
                "INSERT INTO price_history (asset_code, price, price_date) VALUES (?, ?, ?)",
                params!["018966", 1.50, "2026-12-07"],
            )
            .expect("老记录");
        let rows = db.recent_price_rows("018966", 2).expect("读历史");
        assert_eq!(rows[1].0, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap());
        assert_eq!(rows[1].2, None, "老记录没有价值日");
    }
}
