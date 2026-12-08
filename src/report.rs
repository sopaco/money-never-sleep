use anyhow::Result;
use chrono::{Datelike, Local};
use comfy_table::{Cell, Color, Table, modifiers::UTF8_ROUND_CORNERS, presets::UTF8_FULL};
use std::fs;

use unicode_width::UnicodeWidthStr;

use crate::config::AppConfig;

/// 按终端显示宽度补齐（中文占 2 列），避免 {:<n} 按字符数补齐导致的错位
fn pad_display(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - w))
    }
}
use crate::models::Position;
use crate::strategy::{
    ExecutionCard, LegPlan, NO_INSTRUMENT_REASON, RebalancePlan, RiskAdvice, RiskWarning,
};

/// 「缺标的」原因在 CLI 侧的下一步动作（引擎只存原因，去处由各界面拼）。
pub const NO_INSTRUMENT_ACTION_CLI: &str = "，用 mns add 补齐";

/// 把引擎原因转成 CLI 展示文本：缺标的时补上「怎么补」，其余原因原样返回。
fn cli_reason(reason: &str) -> String {
    if reason == NO_INSTRUMENT_REASON {
        format!("{reason}{NO_INSTRUMENT_ACTION_CLI}")
    } else {
        reason.to_owned()
    }
}

/// 无动作时的真实原因：不能一律归为“在带宽内”。
#[derive(Clone)]
enum NoAction<'a> {
    /// 现金与持仓都为 0
    EmptyAccount,
    /// 所有腿都真实落在偏离带内
    InBand,
    /// 有腿被最小交易额 / 持有期 / 资金等规则挡住
    Blocked(Vec<&'a LegPlan>),
}

fn no_action_reason(plan: &RebalancePlan) -> NoAction<'_> {
    if plan.total_assets <= 0.0 {
        return NoAction::EmptyAccount;
    }
    let blocked: Vec<&LegPlan> = plan
        .legs
        .iter()
        .filter(|l| {
            !l.hold_reason
                .as_deref()
                .map(|r| r.contains("在带宽"))
                .unwrap_or(true)
        })
        .collect();
    if blocked.is_empty() {
        NoAction::InBand
    } else {
        NoAction::Blocked(blocked)
    }
}

/// 本月操作概况（用于报告 TL;DR 的第 4 行）。
#[derive(Debug, Clone, Default)]
pub struct MonthActivity {
    /// 本月已发生的买卖笔数
    pub trades: usize,
    /// 本月已发生交易的估算费用（按现行费率）
    pub estimated_fees: f64,
    /// 本年度已发生的买卖笔数（用于年度交易预算披露）
    pub year_trades: usize,
    /// 本月（自然月）已执行的买入合计；卖出不计入定投执行
    pub month_bought: f64,
    /// 本月已执行买入按持仓类别汇总，名称已本地化（如「A股」）。顺序固定。
    pub month_spend: Vec<(String, f64)>,
    /// 本月已执行但代码已不在持仓池的金额（不猜类别）
    pub unclassified_spent: f64,
    /// 上月已执行的买入合计（用于「上月遗留待补」一行）
    pub prev_month_bought: f64,
    /// 上月月份标签，如「11 月」
    pub prev_month_label: String,
    /// 上月已执行买入按类别汇总
    pub prev_month_spend: Vec<(String, f64)>,
    /// 上月已执行但代码已不在持仓池的金额
    pub prev_unclassified_spent: f64,
}

/// 汇总本月已发生的交易笔数与按现行费率估算的费用。
///
/// 卖出费按 30 天持有期估算（实际可能更低或更高），只用于报告量级参考。
/// 报告、CLI 与 GUI 共用这一份，避免「本月已执行」三处各算一遍。
pub fn month_activity(db: &crate::db::Database, config: &AppConfig) -> Result<MonthActivity> {
    let txs = db.list_transactions(500)?;
    let positions = db.list_positions()?;
    let now = Local::now();
    let prefix = now.format("%Y-%m").to_string();
    let year_prefix = now.format("%Y").to_string();
    let mut activity = MonthActivity::default();
    for tx in txs.iter().filter(|t| t.tx_date.starts_with(&prefix)) {
        activity.trades += 1;
        let amount = tx.amount.abs();
        activity.estimated_fees += if tx.tx_type == "buy" {
            amount * config.costs.buy_rate()
        } else {
            amount * config.costs.total_sell_rate(30)
        };
    }
    // 年度交易预算披露：把日频信号压缩为可执行建议，避免逐日跟单突破 10-20 次/年
    activity.year_trades = txs
        .iter()
        .filter(|t| t.tx_date.starts_with(&year_prefix))
        .count();

    // 定投执行只认买入；按持仓类别汇总，代码已不在持仓池的标「未归类」。
    let (month_bought, month_spend, unclassified_spent) =
        spend_by_category(&txs, &positions, &prefix);
    activity.month_bought = month_bought;
    activity.month_spend = month_spend;
    activity.unclassified_spent = unclassified_spent;

    // 上月同口径：用于把「上月遗留待补」和「本月计划」分成两行，不混成一笔。
    let today = now.date_naive();
    let prev_month = today.with_day(1).unwrap_or(today) - chrono::Duration::days(1);
    let prev_prefix = prev_month.format("%Y-%m").to_string();
    let (prev_bought, prev_spend, prev_unclassified) =
        spend_by_category(&txs, &positions, &prev_prefix);
    activity.prev_month_bought = prev_bought;
    activity.prev_month_spend = prev_spend;
    activity.prev_unclassified_spent = prev_unclassified;
    activity.prev_month_label = format!("{} 月", chrono::Datelike::month(&prev_month));

    Ok(activity)
}

/// 某个月的买入流水按持仓类别汇总。返回 (合计, 分类合计, 未归类)。
fn spend_by_category(
    txs: &[crate::models::Transaction],
    positions: &[Position],
    month_prefix: &str,
) -> (f64, Vec<(String, f64)>, f64) {
    const ORDER: [&str; 3] = ["us_stocks", "cn_stocks", "counter_cyclical"];
    let mut sums: Vec<(String, f64)> = ORDER
        .iter()
        .map(|key| (crate::strategy::category_cn(key).to_string(), 0.0))
        .collect();
    let mut unclassified = 0.0;
    let mut total = 0.0;
    for tx in txs
        .iter()
        .filter(|t| t.tx_type == "buy" && t.tx_date.starts_with(month_prefix))
    {
        let amount = tx.amount.abs();
        total += amount;
        match positions.iter().find(|p| p.asset_code == tx.asset_code) {
            Some(pos) => {
                let name = crate::strategy::category_cn(&pos.category);
                if let Some((_, sum)) = sums.iter_mut().find(|(label, _)| label == name) {
                    *sum += amount;
                } else {
                    unclassified += amount;
                }
            }
            None => unclassified += amount,
        }
    }
    sums.retain(|(_, sum)| *sum > 0.0);
    (total, sums, unclassified)
}

/// 日报口径披露：把「日频建议」与「回测结论」的口径差异写进报告本身，
/// 避免用户在看建议时误把长周期代理回测当成实盘预期。
pub fn disclosure(config: &AppConfig) -> String {
    format!(
        "【口径披露】\n\
         \x20 · 本建议基于日频情绪信号（{} 天平滑 + {} 天区间确认 + 决策周期 {:?}），\n\
         \x20\x20\x20 与 `mns backtest` 的默认审计链路同源；\n\
         \x20 · 长周期牛熊检验使用 2016 年至今的代理标的（非实盘持仓），\n\
         \x20\x20\x20 只用于稳健性比较，不得用于实盘收益预测；\n\
         \x20 · 场外 QDII 存在 T+{} 赎回到账与每日限购，指令可能无法一次成交；\n\
         \x20 · 历史回测与置换检验均不代表未来收益，本报告不构成投资建议。\n\n",
        config.rebalance.signal_smooth_days,
        config.rebalance.zone_confirm_days,
        config.backtest.decision_interval,
        config.channels.qdii_feeder.settlement_days,
    )
}

/// 只在展示层把金额向下取整到百位；所有腿金额本身保持精确。
fn round_hundred(v: f64) -> f64 {
    (v / 100.0).floor() * 100.0
}

/// 展示层取到分：让「补边 + 计划」逐位加得回腿合计。
fn round_cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// 小额（<¥100）保留原值，避免费用被抹成 "¥0"。
fn fmt_money(v: f64) -> String {
    if v.abs() < 100.0 {
        format!("¥{:.0}", v)
    } else {
        format!("¥{:.0}", round_hundred(v))
    }
}

/// 「今日变化」的数据：只放已经算好的数字，渲染是纯函数，便于单测锁
/// 「价格未更新时不得打印 0.00%」这类文案契约。
#[derive(Debug, Clone, Default)]
pub struct DayChange {
    pub total: f64,
    /// 严格早于今日的最近一份总资产快照
    pub prev_total: Option<f64>,
    pub prev_date: Option<chrono::NaiveDate>,
    pub legs: Vec<LegDayChange>,
    pub prices: Vec<PriceDayChange>,
    /// 今天被「到期未处理」归档的任务数
    pub expired_tasks: usize,
}

#[derive(Debug, Clone, Default)]
pub struct LegDayChange {
    pub category_cn: String,
    pub drift_pp: f64,
    pub prev_drift_pp: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct PriceDayChange {
    pub code: String,
    pub name: String,
    /// 最近一次记录的价格
    pub latest: f64,
    /// 上一次记录（严格早于今日）；None = 只有一条或今日未更新
    pub previous: Option<f64>,
    /// 上一次记录的价值日（没有则退回抓取日）。跨期涨跌必须标出基准日，
    /// 否则「较上次记录 +6.74%」会被当成单日涨跌。
    pub prev_as_of: Option<chrono::NaiveDate>,
    /// 最近一次记录的价值日
    pub as_of: chrono::NaiveDate,
    /// 最近一次记录是否就是今天
    pub updated_today: bool,
}

fn signed_money(value: f64) -> String {
    format!(
        "{}¥{:.2}",
        if value >= 0.0 { "+" } else { "-" },
        value.abs()
    )
}

/// 「今日变化」三行：账户、腿偏离、个券价格变动；当天有任务过期时再加一行。
///
/// 口径纪律：
/// - 账户与腿都对「严格早于今天」的快照，避免同日重跑拿自己比自己；
/// - 个券只叫「价格变动」，不是「持仓收益」——涨跌与份额、成本无关；
/// - 价格今日未更新时写「价格未更新」，**绝不**用 0.00% 冒充。
pub fn render_day_change(change: &DayChange) -> String {
    let mut out = String::from("【今日变化】\n");

    match (change.prev_total, change.prev_date) {
        (Some(prev), Some(date)) => {
            let delta = change.total - prev;
            let pct = if prev.abs() > 0.01 {
                delta / prev * 100.0
            } else {
                0.0
            };
            out.push_str(&format!(
                "  总资产 ¥{:.2}，较 {} ¥{:.2} {}（{}{:.2}%）\n",
                change.total,
                date.format("%m-%d"),
                prev,
                signed_money(delta),
                if pct >= 0.0 { "+" } else { "-" },
                pct.abs()
            ));
        }
        _ => out.push_str(&format!(
            "  总资产 ¥{:.2}（首日记录，明日起可对比）\n",
            change.total
        )),
    }

    if !change.legs.is_empty() {
        let parts: Vec<String> = change
            .legs
            .iter()
            .map(|leg| match leg.prev_drift_pp {
                Some(prev) => format!(
                    "{} {:+.1}pp（较上次 {:+.1}pp）",
                    leg.category_cn,
                    leg.drift_pp,
                    leg.drift_pp - prev
                ),
                None => format!("{} {:+.1}pp（首次记录）", leg.category_cn, leg.drift_pp),
            })
            .collect();
        out.push_str(&format!("  腿偏离（实际口径）：{}\n", parts.join("、")));
    }

    if !change.prices.is_empty() {
        let parts: Vec<String> = change
            .prices
            .iter()
            .map(|price| {
                if !price.updated_today {
                    format!(
                        "{} {} 价格未更新（最近 {}）",
                        price.code,
                        price.name,
                        price.as_of.format("%m-%d")
                    )
                } else if let Some(previous) = price.previous {
                    if previous > 0.0 {
                        // 跨期涨跌必须带基准日，否则会被读成单日涨跌。
                        let span = price
                            .prev_as_of
                            .map(|day| {
                                format!("{} → {}", day.format("%m-%d"), price.as_of.format("%m-%d"))
                            })
                            .unwrap_or_else(|| format!("至 {}", price.as_of.format("%m-%d")));
                        format!(
                            "{} {} {:+.2}%（{}）",
                            price.code,
                            price.name,
                            (price.latest - previous) / previous * 100.0,
                            span
                        )
                    } else {
                        format!("{} {} 无基准，未计算", price.code, price.name)
                    }
                } else {
                    format!("{} {} 首次记录，明日可对比", price.code, price.name)
                }
            })
            .collect();
        out.push_str(&format!(
            "  个券价格变动（较上次记录）：{}\n",
            parts.join("、")
        ));
    }

    if change.expired_tasks > 0 {
        out.push_str(&format!(
            "  {} 条任务到期未处理，已归档为「已过期未处理」。\n",
            change.expired_tasks
        ));
    }

    out.push('\n');
    out
}

/// 【本月执行】：本月定投进度、上月遗留、执行卡三块放一起。
///
/// 口径纪律：
/// - 「本月」= 自然月；「已执行」只认 `type=buy`，按 `positions.category` 汇总，
///   代码已不在持仓池的标「未归类」；
/// - 「上月遗留待补」是**上个月**的缺口，和本月预算分两行，绝不合并成一个数；
/// - 执行卡只管「本月 ¥500 怎么分」，补记历史（`mns buy --date`）不占本月预算。
pub fn render_month_execution(
    config: &AppConfig,
    activity: &MonthActivity,
    card: &ExecutionCard,
) -> String {
    let monthly = config.cashflow.monthly;
    let mut out = String::from("【本月执行】\n");

    if monthly <= 0.0 {
        out.push_str("  未设置月投入金额：用 `mns plan --monthly <金额>` 或 `mns config cashflow.monthly <金额>` 设置。\n\n");
        return out;
    }

    let gap = (monthly - activity.month_bought).max(0.0);
    out.push_str(&format!(
        "  本月（{} 月）计划 ¥{:.0} · 已执行 ¥{:.2} · 缺口 ¥{:.2}\n",
        Local::now().month(),
        monthly,
        activity.month_bought,
        gap
    ));
    if !activity.month_spend.is_empty() {
        out.push_str(&format!(
            "    本月流水按类别：{}\n",
            spend_parts(&activity.month_spend)
        ));
    }
    if activity.unclassified_spent > 0.01 {
        out.push_str(&format!(
            "    未归类（代码已不在持仓池）¥{:.2}\n",
            activity.unclassified_spent
        ));
    }

    // 上月遗留单独一行：它是上个月的缺口，不是本月预算的一部分。
    if activity.prev_month_bought > 0.01 {
        let prev_gap = (monthly - activity.prev_month_bought).max(0.0);
        if prev_gap > 0.01 {
            out.push_str(&format!(
                "  上月（{}）计划 ¥{:.0} · 已执行 ¥{:.2} · 遗留待补 ¥{:.2}（按上月成交价用 `mns buy --date <成交日>` 补记；不进本月预算）\n",
                activity.prev_month_label, monthly, activity.prev_month_bought, prev_gap
            ));
        } else {
            out.push_str(&format!(
                "  上月（{}）计划 ¥{:.0} · 已执行 ¥{:.2}（已超 ¥{:.2}）\n",
                activity.prev_month_label,
                monthly,
                activity.prev_month_bought,
                activity.prev_month_bought - monthly
            ));
        }
        if !activity.prev_month_spend.is_empty() {
            out.push_str(&format!(
                "    上月流水按类别：{}\n",
                spend_parts(&activity.prev_month_spend)
            ));
        }
        if activity.prev_unclassified_spent > 0.01 {
            out.push_str(&format!(
                "    未归类（代码已不在持仓池）¥{:.2}\n",
                activity.prev_unclassified_spent
            ));
        }
    }

    // ── 执行卡：本月 ¥500 怎么分 ──
    out.push_str(&format!(
        "  执行卡：预算 ¥{:.0} = min(月投 ¥{:.0}, 现金 ¥{:.2})\n",
        card.budget, card.monthly, card.cash
    ));
    if card.budget + 0.01 < card.monthly {
        out.push_str(&format!(
            "    · 现金封顶，少投 ¥{:.2}\n",
            card.monthly - card.budget
        ));
    }
    for leg in &card.legs {
        // 逐腿金额与明细用同一套两位小数，且「补边 + 计划」必须逐位加得回
        // 腿合计：先各自取整再到减法会把 327.48 拆成 77.82 + 249.65。
        let leg_total = round_cents(leg.amount);
        let edge = round_cents(leg.edge_amount);
        let from_plan = round_cents(leg_total - edge);
        let action = if leg.amount > 0.01 {
            format!("本月买入 ¥{leg_total:.2}")
        } else {
            "不买入".to_string()
        };
        let mut detail = String::new();
        if leg.edge_amount > 0.01 {
            detail.push_str(&format!("先补回带宽边缘 ¥{edge:.2}"));
        }
        if leg.plan_amount > 0.01 {
            if !detail.is_empty() {
                detail.push_str("，");
            }
            detail.push_str(&format!("剩余按计划分配 ¥{from_plan:.2}"));
        }
        out.push_str(&format!(
            "  ▸ {} {:.1}%（{:+.1}pp）：{}{}\n",
            leg.category_cn,
            leg.actual_weight,
            leg.drift_pp,
            action,
            if detail.is_empty() {
                String::new()
            } else {
                format!("（{detail}）")
            }
        ));
        if let Some(note) = &leg.note {
            out.push_str(&format!("    · {}\n", cli_reason(note)));
        }
        // 明细与腿合计同一套取整纪律：差额落到金额最大的标的，保证相加逐位相等。
        let item_amounts = crate::strategy::rounded_amounts(
            &leg.items.iter().map(|item| item.amount).collect::<Vec<_>>(),
            leg.amount,
        );
        for (item, amount) in leg.items.iter().zip(item_amounts) {
            out.push_str(&format!(
                "    · {} {} 买入 ¥{:.2}{}\n",
                item.asset_code,
                item.asset_name,
                amount,
                item.note
                    .as_deref()
                    .map(|n| format!("（{n}）"))
                    .unwrap_or_default()
            ));
        }
    }

    if card.total_buy > 0.01 {
        out.push_str(&format!(
            "  合计买入 ¥{:.2}（费用前）｜预计申购费约 ¥{:.2}（按现行费率估算）\n",
            card.total_buy,
            card.estimated_fees(&config.costs)
        ));
    } else {
        out.push_str("  合计买入 ¥0：本月执行卡没有可执行的下单。\n");
    }
    if let Some(note) = &card.unallocated_note {
        out.push_str(&format!("  未分配：{}\n", note));
    }
    let coverage = if card.diagnostic_buy > 0.01 {
        format!(
            "；本月执行卡覆盖其中 ¥{:.2}，剩余缺口由后续月份定投补足",
            card.diagnostic_covered()
        )
    } else {
        String::new()
    };
    out.push_str(&format!(
        "  再平衡诊断：若一次买回目标需买入 ¥{:.2}、卖出 ¥{:.2}{coverage}（不是今日执行额）\n",
        card.diagnostic_buy, card.diagnostic_sell
    ));
    if let Some(note) = &card.sell_note {
        out.push_str(&format!("  {}\n", note));
    }
    out.push('\n');
    out
}

fn spend_parts(spend: &[(String, f64)]) -> String {
    spend
        .iter()
        .map(|(name, amount)| format!("{} ¥{:.2}", name, amount))
        .collect::<Vec<_>>()
        .join("、")
}

pub fn generate_report(
    config: &AppConfig,
    score: f64,
    rating: &str,
    raw_score: f64,
    raw_zone: &str,
    decision_note: &str,
    previous_close: Option<f64>,
    previous_1_week: Option<f64>,
    previous_1_month: Option<f64>,
    previous_1_year: Option<f64>,
    cash_balance: f64,
    positions: &[Position],
    plan: &RebalancePlan,
    execution: &ExecutionCard,
    risk_warnings: &[RiskWarning],
    activity: &MonthActivity,
    price_age_days: Option<i64>,
    // C3 资产曲线的追踪起点（最早每日快照日期），None = 尚未启用
    tracking_since: Option<chrono::NaiveDate>,
    day_change: &DayChange,
) -> Result<String> {
    let today = Local::now();
    let weekday = match today.weekday().num_days_from_monday() {
        0 => "Monday",
        1 => "Tuesday",
        2 => "Wednesday",
        3 => "Thursday",
        4 => "Friday",
        5 => "Saturday",
        _ => "Sunday",
    };
    let date_str = today.format("%Y-%m-%d").to_string();

    let mut report = String::new();

    // Header
    report.push_str(&format!(
        "═══════════════════════════════════════════════════\n\
         逆情绪投资助手 - 每日策略报告\n\
         {} ({})\n\
         ═════════════════════════════════════════════════\n\n",
        date_str, weekday
    ));

    if let Some(days) = price_age_days.filter(|d| *d >= 1) {
        report.push_str(&format!(
            "⚠ 价格数据为 {} 天前，以下市值与建议可能已失真，请先运行 `mns update-prices`。\n\n",
            days
        ));
    }

    // 结论先行：四行 TL;DR，长文保留在后面
    let fees = plan.estimated_fees(&config.costs);
    let no_action = no_action_reason(plan);
    // 无可执行标的（产品 C 批发现，R1 修正到引擎层）：腿级金额算得出来，
    // 不代表买得到——该类别一个标的都没有时，calculate_rebalance_plan 会把
    // 这条腿清零并挂上 NO_INSTRUMENT_REASON。这里只认这条原因，不再自己看
    // items 空不空：同一件事两种判断，正是 CLI 与结论卡各说各话的根源。
    let no_executable_buy = !plan.has_action()
        && plan
            .legs
            .iter()
            .any(|l| l.hold_reason.as_deref() == Some(NO_INSTRUMENT_REASON));
    // 决策版的操作金额只认执行卡；再平衡金额只作诊断，不混进执行清单。
    let action_line = if execution.total_buy > 0.01 {
        if plan.total_sell > 0.01 {
            format!(
                "买入 ¥{:.2}（本月执行卡，预算 ¥{:.0}）；再平衡诊断另需卖出 ¥{:.2}（需你确认，不是今日执行额）",
                execution.total_buy, execution.budget, plan.total_sell
            )
        } else {
            format!(
                "买入 ¥{:.2}（本月执行卡，预算 ¥{:.0}）",
                execution.total_buy, execution.budget
            )
        }
    } else if plan.total_sell > 0.01 {
        format!(
            "卖出 ¥{:.2}（再平衡诊断，需你确认，不是今日执行额）",
            plan.total_sell
        )
    } else if no_executable_buy {
        if positions.is_empty() {
            "资金已就位，但标的池为空——先 `mns add <代码> <名称> <类别>` 建池".to_string()
        } else {
            "目标类别下暂无可执行标的——用 `mns add` 补齐对应类别后再执行".to_string()
        }
    } else {
        match &no_action {
            // “纪律正常运转”只留给真正的带宽内不动；空账户/规则阻塞是另一回事
            NoAction::InBand => execution
                .unallocated_note
                .clone()
                .unwrap_or_else(|| "本周无需操作——这是纪律正常运转的状态".to_string()),
            NoAction::EmptyAccount => "本周无法给出操作建议——账户暂无资金".to_string(),
            NoAction::Blocked(_) => "本周暂不操作（受最小交易额 / 持有期等规则限制）".to_string(),
        }
    };

    let worst_leg = plan.legs.iter().max_by(|a, b| {
        a.drift_pp
            .abs()
            .partial_cmp(&b.drift_pp.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let why_line = if no_executable_buy {
        format!(
            "情绪 {}（{:.0} 分），目标风险仓位 {:.0}%——暂无可执行标的，建池后下个决策日即可执行",
            rating, score, plan.target_risk_weight
        )
    } else if execution.total_buy > 0.01 {
        format!(
            "情绪 {}（{:.0} 分），目标风险仓位 {:.0}%，当前 {:.0}%；本月定投先补超带腿，再按计划分配",
            rating, score, plan.target_risk_weight, plan.current_risk_weight
        )
    } else if plan.has_action() {
        format!(
            "情绪 {}（{:.0} 分），目标风险仓位 {:.0}%，当前 {:.0}%",
            rating, score, plan.target_risk_weight, plan.current_risk_weight
        )
    } else {
        match &no_action {
            NoAction::InBand => match worst_leg {
                Some(l) => format!(
                    "情绪 {}（{:.0} 分），各腿偏离均在 ±{:.1}pp 内（最大 {} {:+.1}pp）",
                    rating, score, plan.band_pp, l.category_cn, l.drift_pp
                ),
                None => format!("情绪 {}（{:.0} 分），无持仓可调", rating, score),
            },
            NoAction::EmptyAccount => format!(
                "情绪 {}（{:.0} 分）——现金与持仓均为 ¥0，先 `mns cash set <金额>` 注资",
                rating, score
            ),
            NoAction::Blocked(legs) => {
                let reasons: Vec<String> = legs
                    .iter()
                    .take(2)
                    .map(|l| {
                        format!(
                            "{}：{}",
                            l.category_cn,
                            l.hold_reason
                                .as_deref()
                                .map(cli_reason)
                                .unwrap_or_else(|| "暂不建议操作".to_owned())
                        )
                    })
                    .collect();
                format!("情绪 {}（{:.0} 分）——{}", rating, score, reasons.join("；"))
            }
        }
    };

    let fee_line = if execution.total_buy > 0.01 {
        let exec_fees = execution.total_buy * config.costs.buy_rate();
        if exec_fees < 1.0 {
            "预计费用：¥0（本月执行卡金额很小）".to_string()
        } else {
            format!(
                "预计费用：约 {}（本月执行卡买入，按现行费率估算）",
                fmt_money(exec_fees)
            )
        }
    } else if no_executable_buy {
        "预计费用：—（无可执行标的）".to_string()
    } else if fees < 1.0 {
        "预计费用：¥0（本次无需交易）".to_string()
    } else {
        format!(
            "预计费用：约 {}（按现行费率估算，含阶梯赎回费；赎回费按最早买入日估算，可能偏低）",
            fmt_money(fees)
        )
    };

    let drift_line = match &no_action {
        NoAction::EmptyAccount => {
            "账户未注资，暂无偏离可言；先 `mns cash set <金额>` 注资".to_string()
        }
        _ => match worst_leg {
            Some(l) => format!(
                "本月已操作 {} 笔，累计估算费用 {}；偏离最大：{} {:+.1}pp",
                activity.trades,
                fmt_money(activity.estimated_fees),
                l.category_cn,
                l.drift_pp
            ),
            None => format!(
                "本月已操作 {} 笔，累计估算费用 {}",
                activity.trades,
                fmt_money(activity.estimated_fees)
            ),
        },
    };

    report.push_str("【本周结论】\n");
    report.push_str(&format!("  1. 操作：{}\n", action_line));
    report.push_str(&format!("  2. 原因：{}\n", why_line));
    report.push_str(&format!("  3. {}\n", fee_line));
    report.push_str(&format!("  4. {}\n", drift_line));
    let budget = &config.backtest;
    let over = activity.year_trades > budget.annual_trade_budget_max as usize;
    report.push_str(&format!(
        "  5. 年度交易预算：本年已操作 {} 笔 / 预算 {}-{} 次{}\n\n",
        activity.year_trades,
        budget.annual_trade_budget_min,
        budget.annual_trade_budget_max,
        if over {
            "（已超预算，建议仅执行决策日建议）"
        } else {
            ""
        }
    ));

    // 市场情绪（决策分数 = 平滑/确认后的信号，见 src/signal.rs；
    // 当日原始值仅展示，不再直接驱动仓位）
    //
    // 档位语义如实披露：core_blend 把曲线向满仓收缩 = 抬高常驻仓位 + 收窄摆幅，
    // 这**提高**而不是降低风险（回撤最小的是无档位/曲线原样），不能让用户
    // 把"稳健"档误读为"更小回撤"。
    let profile_note = if config.profile.core_blend > 0.0 {
        "档位会抬高常驻仓位并收窄择时摆幅，这不降低风险；追求更小回撤可评估无档位"
    } else {
        "无档位：目标仓位完全由你的曲线决定，择时摆幅最大"
    };
    report.push_str(&format!("【风险档位】{}\n", config.profile_label()));
    // 两个数同源不同档：中性档是档位的中枢，今日档是当前情绪对应的台阶。
    // 只印中枢会让读者把它当成"今天的目标"，与下方的调仓计划对不上。
    report.push_str(&format!(
        "  中性档（{:.0}–{:.0} 分）目标 {:.0}% · 今日{}档目标 {:.0}%\n",
        config.thresholds.fear,
        config.thresholds.neutral,
        config.effective_neutral_weight(),
        rating,
        config.target_weight_for(score)
    ));
    report.push_str(&format!("  {}\n\n", profile_note));
    report.push_str("【市场情绪】\n");
    report.push_str(&format!(
        "  CNN 恐贪指数(今日): {:.2} ({})\n",
        raw_score, raw_zone
    ));
    report.push_str(&format!(
        "  决策分数(平滑{}天): {:.2} ({})\n",
        config.rebalance.signal_smooth_days, score, rating
    ));
    if !decision_note.is_empty() {
        report.push_str(&format!("  信号说明: {}\n", decision_note));
    }
    if let Some(pc) = previous_close {
        report.push_str(&format!("  前日收盘: {:.2}", pc));
    }
    if let Some(pw) = previous_1_week {
        report.push_str(&format!(" | 周环比: {:.2} → {:.2}", pw, raw_score));
    }
    report.push('\n');
    if let Some(pm) = previous_1_month {
        report.push_str(&format!("  月环比: {:.2} → {:.2}", pm, raw_score));
    }
    if let Some(py) = previous_1_year {
        report.push_str(&format!(" | 年同比: {:.2} → {:.2}", py, raw_score));
    }
    report.push_str("\n\n");

    // `.sum()` 在空迭代器（无持仓）上返回 -0.0（IEEE 754 加法恒等元的符号），
    // 数值上等于 0.0 不影响后续计算，但 "{:.2}" 会原样打印成 "¥-0.00" 误导用户，
    // 因此用 "+ 0.0" 归一化符号（-0.0 + 0.0 == 0.0，对非零值无影响）。
    let total_mv: f64 = positions
        .iter()
        .map(|p| p.market_value_or_cost())
        .sum::<f64>()
        + 0.0;
    let total_assets = cash_balance + total_mv;
    let today_date = today.date_naive();

    report.push_str("【账户概览】\n");
    report.push_str(&format!("  现金余额: ¥{:.2}\n", cash_balance));
    report.push_str(&format!("  持仓市值: ¥{:.2}\n", total_mv));
    report.push_str(&format!("  总资产:   ¥{:.2}\n", total_assets));
    if let Some(since) = tracking_since {
        report.push_str(&format!(
            "  （资产曲线自 {} 起每日追踪，此前无记录）\n",
            since.format("%Y-%m-%d")
        ));
    }
    report.push('\n');

    if !positions.is_empty() {
        report.push_str("  持仓明细:\n");

        let mut table = Table::new();
        table
            .load_preset(UTF8_FULL)
            .apply_modifier(UTF8_ROUND_CORNERS);
        table.set_header(vec![
            Cell::new("代码"),
            Cell::new("名称"),
            Cell::new("份额"),
            Cell::new("成本价"),
            Cell::new("现价"),
            Cell::new("年化收益"),
            Cell::new("绝对收益"),
        ]);

        for pos in positions {
            let ann_str = match pos
                .annualized_return_with_min_days(&today_date, config.settings.min_holding_days)
            {
                Some(r) => format!("{:+.1}%", r * 100.0),
                None => "N/A".to_string(),
            };
            let abs_str = match pos.absolute_return() {
                Some(r) => format!("{:+.1}%", r * 100.0),
                None => "N/A".to_string(),
            };
            let cur_str = match pos.current_price {
                Some(p) => format!("{:.2}", p),
                None => "-".to_string(),
            };

            let mut ann_cell = Cell::new(&ann_str);
            if let Some(r) =
                pos.annualized_return_with_min_days(&today_date, config.settings.min_holding_days)
            {
                if r * 100.0 >= config.settings.annualized_target_high {
                    ann_cell = ann_cell.fg(Color::Green);
                } else if r < 0.0 {
                    ann_cell = ann_cell.fg(Color::Red);
                }
            }

            table.add_row(vec![
                Cell::new(&pos.asset_code),
                Cell::new(&pos.asset_name),
                Cell::new(format!("{:.2}", pos.shares)),
                Cell::new(format!("{:.2}", pos.cost_price)),
                Cell::new(&cur_str),
                ann_cell,
                Cell::new(&abs_str),
            ]);
        }

        for line in table.to_string().lines() {
            report.push_str(&format!("  {}\n", line));
        }
        report.push('\n');
    }

    report.push_str(&render_day_change(day_change));

    // ── 再平衡诊断（目标仓位 + 偏离带） ──
    report.push_str(
        "【再平衡诊断】（若一次买回目标所需，不是今日执行额；本月实际执行见【本月执行】）\n",
    );
    report.push_str(&format!(
        "  风险资产目标 {:.1}%  当前 {:.1}%  偏离 {:+.1}pp\n",
        plan.target_risk_weight,
        plan.current_risk_weight,
        plan.current_risk_weight - plan.target_risk_weight
    ));
    // 偏离带是逐腿判定的（strategy.rs: drift_pp.abs() <= band），与总仓位偏离无关。
    // 并排印会让人以为“总偏离超过带宽就该补回目标”，实际只补超带宽的那条腿。
    report.push_str(&format!(
        "  偏离带 ±{:.1}pp 按腿判定（仅超带宽的腿才调仓，总仓位不必然回到目标）\n",
        plan.band_pp
    ));
    report.push_str(&format!(
        "  总资产 ¥{:.2}（现金 ¥{:.2}）\n\n",
        plan.total_assets, plan.cash_balance
    ));

    let mut plan_table = Table::new();
    plan_table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS);
    plan_table.set_header(vec![
        Cell::new("类别"),
        Cell::new("目标"),
        Cell::new("当前"),
        Cell::new("偏离"),
        Cell::new("诊断"),
    ]);
    for leg in &plan.legs {
        let action = if leg.amount > 0.0 {
            format!("买入 ¥{:.0}", leg.amount)
        } else if leg.amount < 0.0 {
            format!("卖出 ¥{:.0}", -leg.amount)
        } else {
            "不动作".to_string()
        };
        let mut drift_cell = Cell::new(format!("{:+.1}pp", leg.drift_pp));
        if leg.drift_pp.abs() > plan.band_pp {
            drift_cell = drift_cell.fg(if leg.drift_pp > 0.0 {
                Color::Red
            } else {
                Color::Green
            });
        }
        plan_table.add_row(vec![
            Cell::new(&leg.category_cn),
            Cell::new(format!("{:.1}%", leg.target_weight)),
            Cell::new(format!("{:.1}%", leg.current_weight)),
            drift_cell,
            Cell::new(action),
        ]);
    }
    for line in plan_table.to_string().lines() {
        report.push_str(&format!("  {}\n", line));
    }
    report.push('\n');

    for leg in &plan.legs {
        if leg.items.is_empty() && leg.hold_reason.is_none() {
            continue;
        }
        report.push_str(&format!("  ▸ {}\n", leg.category_cn));
        if let Some(reason) = &leg.hold_reason {
            report.push_str(&format!("    · {}\n", cli_reason(reason)));
        }
        // 诊断清单也遵守同一取整纪律，避免人类拿计算器加出 1 分钱差。
        let item_amounts = crate::strategy::rounded_amounts(
            &leg.items.iter().map(|item| item.amount).collect::<Vec<_>>(),
            leg.amount,
        );
        for (item, amount) in leg.items.iter().zip(item_amounts) {
            let verb = if amount >= 0.0 { "买入" } else { "卖出" };
            report.push_str(&format!(
                "    · {} ({}): {} ¥{:.2}{}\n",
                item.asset_code,
                item.asset_name,
                verb,
                amount.abs(),
                item.note
                    .as_ref()
                    .map(|n| format!("  [{}]", n))
                    .unwrap_or_default()
            ));
        }
    }
    report.push('\n');

    report.push_str(&render_month_execution(config, activity, execution));

    report.push_str("【再平衡净额（诊断）】\n");
    if plan.has_action() {
        report.push_str(&format!(
            "  {} ¥{:.2}（买入 ¥{:.2} - 卖出 ¥{:.2}）\n",
            plan.net_direction(),
            (plan.total_buy - plan.total_sell).abs(),
            plan.total_buy,
            plan.total_sell
        ));
        if plan.cash_constrained {
            report.push_str("  注: 可用资金不足以补足全部缺口，已按缺口比例分配\n");
        }
        if plan.total_sell > 0.0 {
            report.push_str(
                "  注: 赎回费按各标的最早买入日估算会偏低（近期定投份额可能仍在费率档内）\n",
            );
        }
        // 补齐“总偏离 vs 逐腿带宽”的口径差：不写明的话，「目标 83%、只买 ¥691」
        // 看起来像算错了——差额来自未超带宽的腿，它们按设计不参与调仓。
        let after = plan.risk_weight_after_rebalance();
        let gap = after - plan.target_risk_weight;
        if gap <= -0.5 {
            report.push_str(&format!(
                "  执行后风险资产 ≈ {:.1}%，仍低于目标 {:.1}pp（仅超带宽的腿被调仓，其余不动）\n",
                after, -gap
            ));
        } else if gap >= 0.5 {
            report.push_str(&format!(
                "  执行后风险资产 ≈ {:.1}%，仍高于目标 {:.1}pp（仅超带宽的腿被调仓，其余不动）\n",
                after, gap
            ));
        }
    } else {
        match &no_action {
            NoAction::EmptyAccount => {
                report.push_str("  今日无需调仓 —— 账户暂无资金（现金 + 持仓市值 = ¥0）。\n");
                report.push_str(
                    "  先 `mns cash deposit <金额>` 记外部入金，再运行 `mns report` 看目标仓位。\n",
                );
            }
            NoAction::InBand => {
                report.push_str("  今日无需调仓 —— 各类别偏离均在带宽内，持有即可。\n");
                report.push_str("  这是正常状态：中长线框架下多数月份都不应有动作。\n");
            }
            NoAction::Blocked(legs) => {
                report.push_str("  今日无需调仓，但原因不是偏离在带宽内：\n");
                for l in legs {
                    report.push_str(&format!(
                        "    · {}：{}\n",
                        l.category_cn,
                        l.hold_reason
                            .as_deref()
                            .map(cli_reason)
                            .unwrap_or_else(|| "暂不建议操作".to_owned())
                    ));
                }
            }
        }
    }
    report.push('\n');

    if !risk_warnings.is_empty() {
        report.push_str("【风险警告】\n");
        for w in risk_warnings {
            let advice_str = match &w.advice {
                RiskAdvice::ConsiderBuyMore => {
                    "恐慌环境下浮亏，可能是加仓机会——若基本面未恶化，可考虑逆向加仓"
                }
                RiskAdvice::ReviewFundamentals => "中性环境下浮亏，建议审视基本面是否恶化",
                RiskAdvice::UrgentReview => {
                    "贪婪环境下仍浮亏，需紧急审视——市场普涨时该标的逆势下跌，可能存在结构性问题"
                }
            };
            report.push_str(&format!(
                "  ▸ {} ({}) — 浮亏 {:.1}%\n",
                w.asset_code, w.asset_name, w.loss_ratio
            ));
            report.push_str(&format!("    {}\n", advice_str));
        }
        report.push('\n');
    }

    // 不同情绪区间下的目标仓位预案
    report.push_str("【目标仓位预案】\n");
    if plan.total_assets <= 0.0 {
        // 账户尚未入金（刚 init、还没 `mns cash deposit`）：total_assets 为 0 会让每个区间都
        // 显示 "≈ ¥0"，看起来像计算出了结果，实际只是"没有钱"——先提示注资，不展示误导性的 ¥0 列表。
        report.push_str(
            "  账户暂无资金（现金 + 持仓市值 = ¥0），请先 `mns cash deposit <金额>` 记外部入金，\n",
        );
        report.push_str("  注资后再运行 `mns report` 即可看到各情绪区间对应的目标仓位金额。\n\n");
    } else {
        report.push_str("  情绪进入各区间时的风险资产目标权重:\n");
        if config.target_weight.mode == crate::config::WeightMode::Linear {
            report.push_str("  （线性模式：区间内连续取值，此处取各档上沿锚点）\n");
        }
        // 与「风险档位」里的中性档目标同源，避免同一份报告出现两个“中性”数
        let ladder = config.zone_target_weights();
        let zones = [
            (
                "极度恐慌",
                format!("指数 < {:.0}", config.thresholds.extreme_fear),
                ladder[0],
            ),
            (
                "恐慌",
                format!(
                    "{:.0} ≤ 指数 < {:.0}",
                    config.thresholds.extreme_fear, config.thresholds.fear
                ),
                ladder[1],
            ),
            (
                "中性",
                format!(
                    "{:.0} ≤ 指数 < {:.0}",
                    config.thresholds.fear, config.thresholds.neutral
                ),
                ladder[2],
            ),
            (
                "贪婪",
                format!(
                    "{:.0} ≤ 指数 < {:.0}",
                    config.thresholds.neutral, config.thresholds.greed
                ),
                ladder[3],
            ),
            (
                "极度贪婪",
                format!("指数 ≥ {:.0}", config.thresholds.greed),
                ladder[4],
            ),
        ];
        for (name, desc, weight) in &zones {
            let value = plan.total_assets * weight / 100.0;
            report.push_str(&format!(
                "  · {} ({}): 目标 {:.0}% ≈ ¥{:.0}\n",
                pad_display(name, 10),
                desc,
                weight,
                value
            ));
        }
        report.push('\n');
    }

    // 信号与局限：诚实披露常驻尾注（不随行情变化，固定三行）。
    // 此前该信息只在用户很少运行的 `mns backtest validate` 里；
    // 日报是用户每天看的地方，局限必须出现在这里。
    report.push_str("【信号与局限】\n");
    report.push_str(&format!(
        "  · 决策信号 = CNN 恐贪指数（{}天平滑 + {}天区间确认），为情绪锚\n",
        config.rebalance.signal_smooth_days, config.rebalance.zone_confirm_days
    ));
    report.push_str(
        "  · 趋势锚在长周期代理回测中优于情绪锚，但需≥12个月本地价格历史，实盘暂不可用\n",
    );
    report.push_str("  · 长周期样本 2016-2026 覆盖 2018Q4/2020/2022/2026 回调，但不含 2000-2002 与 2008 型多年期熊市\n\n");
    report.push_str(&disclosure(config));

    report.push_str("\n═══════════════════════════════════════════════════\n");

    Ok(report)
}

/// 非决策日的观察版报告：只读状态与信号，不给买卖建议。
///
/// 与决策版同一套数据源（当日值 + 本地快照平滑），但明确不输出调仓计划，
/// 避免用户被周级噪声牵引操作。下一个决策日按 `rebalance.decision_weekday` 提示。
pub fn generate_observation_report(
    config: &AppConfig,
    signal: &crate::signal::DecisionSignal,
    cash_balance: f64,
    positions: &[Position],
    execution: &ExecutionCard,
    activity: &MonthActivity,
    price_age_days: Option<i64>,
    // C3 资产曲线的追踪起点（最早每日快照日期），None = 尚未启用
    tracking_since: Option<chrono::NaiveDate>,
    day_change: &DayChange,
) -> Result<String> {
    let today = Local::now();
    let weekday = match today.weekday().num_days_from_monday() {
        0 => "Monday",
        1 => "Tuesday",
        2 => "Wednesday",
        3 => "Thursday",
        4 => "Friday",
        5 => "Saturday",
        _ => "Sunday",
    };
    let date_str = today.format("%Y-%m-%d").to_string();

    let mut report = String::new();
    report.push_str(&format!(
        "═══════════════════════════════════════════════════\n\
         逆情绪投资助手 - 观察报告（非决策日，今日不产生买卖建议）\n\
         {} ({})\n\
         ═════════════════════════════════════════════════\n\n",
        date_str, weekday
    ));

    report.push_str(&format!("【风险档位】{}\n", config.profile_label()));
    // 只印中性档会让 77% 看上去像“今天的目标”，与 `mns plan` 的今日档数值冲突。
    // 两个数同源不同档（档位中枢 vs 当前情绪台阶），必须并排出现。
    report.push_str(&format!(
        "  中性档目标 {:.0}% · 今日{}档（{:.1} 分）目标 {:.0}%\n",
        config.effective_neutral_weight(),
        signal.effective_zone,
        signal.effective_score,
        config.target_weight_for(signal.effective_score)
    ));
    report.push_str(&format!(
        "  {}\n\n",
        if config.profile.core_blend > 0.0 {
            "档位会抬高常驻仓位并收窄择时摆幅，这不降低风险；追求更小回撤可评估无档位"
        } else {
            "无档位：目标仓位完全由你的曲线决定，择时摆幅最大"
        }
    ));

    if let Some(days) = price_age_days.filter(|d| *d >= 1) {
        report.push_str(&format!(
            "⚠ 价格数据为 {} 天前，市值可能已失真，请先运行 `mns update-prices`。\n\n",
            days
        ));
    }

    // 观察日也给一句话结论：不操作 + 下一个决策日
    // 日期数学与 signal::next_decision_day 同源，GUI 的"本周结论"也用同一份。
    let next_note = match crate::signal::next_decision_day(
        today.date_naive(),
        config.rebalance.decision_weekday,
    ) {
        None => "每日都是决策日".to_string(),
        Some(next) => {
            let names = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
            let delta = (next - today.date_naive()).num_days();
            format!(
                "下一个决策日：{}（{} 天后）",
                names[(config.rebalance.decision_weekday - 1) as usize],
                delta
            )
        }
    };
    report.push_str("【本周结论】\n");
    report.push_str(&format!(
        "  今日为观察日，不产生买卖建议；{}。\n",
        next_note
    ));
    report.push_str(&format!(
        "  情绪 {}（{:.0} 分），无需按当日情绪操作。\n\n",
        signal.smoothed_zone, signal.smoothed_score
    ));

    // 观察日不给买卖建议，但本月定投与执行卡是纪律事实，照常披露。
    report.push_str(&render_month_execution(config, activity, execution));

    report.push_str("【市场情绪】\n");
    report.push_str(&format!(
        "  CNN 恐贪指数(今日): {:.2} ({})\n",
        signal.raw_score, signal.raw_zone
    ));
    report.push_str(&format!(
        "  决策分数(平滑{}天, 样本{}/{}): {:.2} ({})\n",
        config.rebalance.signal_smooth_days,
        signal.samples_used,
        config.rebalance.signal_smooth_days,
        signal.smoothed_score,
        signal.smoothed_zone
    ));
    report.push_str(&format!("  信号说明: {}\n", signal.note));
    if !signal.confirmed {
        report.push_str("  ⚠ 区间切换未确认，决策沿用旧区间，请勿按当日情绪操作\n");
    }
    report.push('\n');

    // 距离各阈值的余量（决策分数视角）
    report.push_str("【阈值距离】\n");
    let t = &config.thresholds;
    for (name, v) in [
        ("极度恐慌", t.extreme_fear),
        ("恐惧", t.fear),
        ("中性", t.neutral),
        ("贪婪", t.greed),
    ] {
        let d = signal.effective_score - v;
        let dir = if d < 0.0 {
            format!("尚差 {:.1} 分进入", -d)
        } else {
            format!("高出 {:.1} 分", d)
        };
        report.push_str(&format!("  进入「{}」({:.0}): {}\n", name, v, dir));
    }
    report.push('\n');

    // 账户概览（简版，只展示不动手）
    let total_mv: f64 = positions
        .iter()
        .map(|p| p.market_value_or_cost())
        .sum::<f64>()
        + 0.0;
    let total = cash_balance + total_mv;
    let risk_weight = if total > 0.0 {
        total_mv / total * 100.0
    } else {
        0.0
    };
    report.push_str("【账户概览】\n");
    report.push_str(&format!("  现金余额: ¥{:.2}\n", cash_balance));
    report.push_str(&format!("  持仓市值: ¥{:.2}\n", total_mv));
    report.push_str(&format!("  总资产:   ¥{:.2}\n", total));
    report.push_str(&format!("  风险资产权重: {:.1}%\n", risk_weight));
    if let Some(since) = tracking_since {
        report.push_str(&format!(
            "  （资产曲线自 {} 起每日追踪，此前无记录）\n",
            since.format("%Y-%m-%d")
        ));
    }
    report.push('\n');

    report.push_str(&render_day_change(day_change));

    let dw = config.rebalance.decision_weekday;
    if dw >= 1 && dw <= 7 {
        let names = ["一", "二", "三", "四", "五", "六", "日"];
        let today_wd = today.weekday().num_days_from_monday() as usize + 1; // 周一=1
        let mut gap = dw as i64 - today_wd as i64;
        if gap <= 0 {
            gap += 7;
        }
        report.push_str(&format!(
            "提示: 决策日为每周{}，{} 天后出决策版报告；非决策日的建议一律忽略。\n",
            names[dw as usize - 1],
            gap
        ));
    }
    report.push_str(&disclosure(config));
    Ok(report)
}

pub fn save_report(config: &AppConfig, content: &str) -> Result<String> {
    let now = Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    // 配置里的 `./reports` 必须解析成应用数据目录下的绝对路径。直接用原始
    // 值会落到进程 cwd；GUI 从 Finder 启动时 cwd 是只读的 `/`，写入即失败。
    let output_dir = config.report_dir();
    fs::create_dir_all(&output_dir)?;

    let filepath = output_dir.join(format!("{}.txt", date_str));
    // 同日多次运行：追加而非覆盖。"先留档再决策"要求每次运行的快照都
    // 可回溯——如同日切换档位后重跑，两份报告应能对照（此前 fs::write
    // 会静默销毁更早的版本）。
    if filepath.exists() {
        let mut previous = fs::read_to_string(&filepath)?;
        previous.push_str(&format!(
            "\n\n═══════════ 追加运行 {} ═════════════════════════════\n\n",
            now.format("%H:%M:%S")
        ));
        previous.push_str(content);
        fs::write(&filepath, previous)?;
    } else {
        fs::write(&filepath, content)?;
    }

    Ok(filepath.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::LegItem;

    fn plan(total: f64, legs: Vec<LegPlan>) -> RebalancePlan {
        RebalancePlan {
            target_risk_weight: 60.0,
            current_risk_weight: 0.0,
            total_assets: total,
            cash_balance: total,
            band_pp: 4.0,
            legs,
            total_sell: 0.0,
            total_buy: 0.0,
            cash_constrained: false,
        }
    }

    fn leg(cat: &str, reason: Option<&str>) -> LegPlan {
        LegPlan {
            category: cat.to_string(),
            category_cn: cat.to_string(),
            target_weight: 50.0,
            current_weight: 0.0,
            drift_pp: -50.0,
            actual_weight: 0.0,
            actual_drift_pp: -50.0,
            amount: 0.0,
            hold_reason: reason.map(|s| s.to_string()),
            items: Vec::new(),
        }
    }

    fn make_report(config: &AppConfig) -> String {
        let p = plan(
            100_000.0,
            vec![leg("us_stocks", Some("偏离 +2.0pp 在带宽 ±4.0pp 内"))],
        );
        let execution = execution_for(&p);
        generate_report(
            config,
            50.0,
            "中性",
            50.0,
            "中性",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[],
            &p,
            &execution,
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap()
    }

    /// 测试用执行卡：金额沿用传入的再平衡计划，只锁报告接线，不重算策略。
    fn execution_for(p: &RebalancePlan) -> ExecutionCard {
        ExecutionCard {
            monthly: p.total_buy.max(0.0),
            budget: p.total_buy.max(0.0),
            cash: p.cash_balance,
            total_assets: p.total_assets,
            band_pp: p.band_pp,
            total_buy: p.total_buy.max(0.0),
            diagnostic_buy: p.total_buy,
            diagnostic_sell: p.total_sell,
            ..ExecutionCard::default()
        }
    }

    #[test]
    fn 决策报告包含信号与局限尾注() {
        let report = make_report(&AppConfig::default_config());
        assert!(report.contains("【信号与局限】"), "诚实披露尾注应存在");
        assert!(report.contains("情绪锚"));
        assert!(report.contains("趋势锚"));
        assert!(report.contains("多年期熊市"), "熊市未检验的局限应披露");
        assert!(report.contains("年度交易预算"), "应披露年度交易预算");
        assert!(report.contains("【口径披露】"), "应披露信号与回测口径差异");
        assert!(report.contains("T+7"), "应披露场外 QDII 赎回结算约束");
    }

    #[test]
    fn 执行卡逐腿金额与补边计划逐位相加() {
        // 报告、CLI、GUI 同源；展示层取到分，且「补边 + 计划」必须加得回腿合计，
        // 不能出现 327.48 = 77.82 + 249.65 这种少一分的账。
        let mut config = AppConfig::default_config();
        config.cashflow.monthly = 500.0;
        let card = ExecutionCard {
            monthly: 500.0,
            budget: 500.0,
            cash: 2660.60,
            total_assets: 9691.86,
            band_pp: 6.0,
            total_buy: 327.48,
            legs: vec![crate::strategy::ExecutionLeg {
                category: "us_stocks".to_owned(),
                category_cn: "美股".to_owned(),
                target_weight: 37.4,
                actual_weight: 30.6,
                drift_pp: -6.8,
                amount: 327.48,
                edge_amount: 77.82,
                plan_amount: 249.66,
                items: vec![
                    crate::strategy::LegItem {
                        asset_code: "018966".to_owned(),
                        asset_name: "汇添富纳斯达克100ETF".to_owned(),
                        amount: 165.26,
                        note: None,
                        holding_days: None,
                    },
                    crate::strategy::LegItem {
                        asset_code: "539001".to_owned(),
                        asset_name: "建信纳斯达克100ETF".to_owned(),
                        amount: 162.21,
                        note: None,
                        holding_days: None,
                    },
                ],
                note: None,
            }],
            ..ExecutionCard::default()
        };
        let out = render_month_execution(&config, &MonthActivity::default(), &card);
        assert!(
            out.contains("本月买入 ¥327.48（先补回带宽边缘 ¥77.82，剩余按计划分配 ¥249.66）"),
            "{out}"
        );
        // 独立四舍五入会得到 165.26 + 162.21 = 327.47；差额必须落到最大一只。
        assert!(
            out.contains("018966 汇添富纳斯达克100ETF 买入 ¥165.27"),
            "{out}"
        );
        assert!(
            out.contains("539001 建信纳斯达克100ETF 买入 ¥162.21"),
            "{out}"
        );
    }

    #[test]
    fn 再平衡诊断文案自己能说清是什么() {
        // 人类看不懂「再平衡 ¥659.34 仅诊断」：必须回答「这是什么 / 本月
        // 补了多少 / 剩下怎么办」。这段文案是验收口径，改措辞先改这里。
        let mut config = AppConfig::default_config();
        config.cashflow.monthly = 500.0;
        let card = ExecutionCard {
            monthly: 500.0,
            budget: 500.0,
            cash: 2660.60,
            total_assets: 9691.86,
            band_pp: 6.0,
            total_buy: 327.48,
            diagnostic_buy: 659.34,
            diagnostic_sell: 0.0,
            legs: vec![crate::strategy::ExecutionLeg {
                category: "us_stocks".to_owned(),
                category_cn: "美股".to_owned(),
                target_weight: 37.4,
                actual_weight: 30.6,
                drift_pp: -6.8,
                amount: 327.48,
                edge_amount: 77.82,
                plan_amount: 249.66,
                items: Vec::new(),
                note: None,
            }],
            ..ExecutionCard::default()
        };
        let out = render_month_execution(&config, &MonthActivity::default(), &card);
        assert!(out.contains("若一次买回目标需买入 ¥659.34"), "{out}");
        assert!(out.contains("本月执行卡覆盖其中 ¥327.48"), "{out}");
        assert!(out.contains("剩余缺口由后续月份定投补足"), "{out}");
        assert!(out.contains("不是今日执行额"), "{out}");
    }

    #[test]
    fn 观察版报告也应包含口径披露() {
        let c = AppConfig::default_config();
        let hist = crate::signal::ScoreHistory::new();
        let s = crate::signal::compute(&c, 50.0, &hist, chrono::Local::now().date_naive());
        let r = generate_observation_report(
            &c,
            &s,
            0.0,
            &[],
            &ExecutionCard::default(),
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        assert!(r.contains("【口径披露】"));
    }

    #[test]
    fn 观察版报告同时给出中性档与今日档目标() {
        // 只印中性档会让 77% 被读成“今天的目标”，与 `mns plan` 的今日档数值冲突。
        // 两个数同源不同档，必须在同一行并排出现。
        let c = AppConfig::default_config();
        let hist = crate::signal::ScoreHistory::new();
        let s = crate::signal::compute(&c, 50.0, &hist, chrono::Local::now().date_naive());
        let r = generate_observation_report(
            &c,
            &s,
            0.0,
            &[],
            &ExecutionCard::default(),
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        let want = format!(
            "中性档目标 {:.0}% · 今日{}档（{:.1} 分）目标 {:.0}%",
            c.effective_neutral_weight(),
            s.effective_zone,
            s.effective_score,
            c.target_weight_for(s.effective_score)
        );
        assert!(
            r.contains(&want),
            "观察版应并排给出两个档位目标，实际：\n{r}"
        );
    }

    #[test]
    fn 调仓计划声明带宽按腿判定() {
        // 「目标 83%、偏离 -12.9pp、带宽 ±6pp」却只买 ¥691：不写明带宽是逐腿的，
        // 读者会以为超带宽就该补回目标。
        let report = make_report(&AppConfig::default_config());
        assert!(report.contains("按腿判定"), "带宽口径必须写明是按腿判定");
    }

    #[test]
    fn 执行后仍低于目标时给出残差() {
        let config = AppConfig::default_config();
        let mut p = plan(
            100_000.0,
            vec![leg("us_stocks", Some("偏离 -5.8pp 在带宽 ±4.0pp 内"))],
        );
        p.current_risk_weight = 70.0;
        p.target_risk_weight = 83.0;
        p.total_buy = 691.0;
        p.legs[0].items = vec![LegItem {
            asset_code: "007605".into(),
            asset_name: "沪深300红利低波".into(),
            amount: 691.0,
            note: None,
            holding_days: None,
        }];
        let r = generate_report(
            &config,
            37.0,
            "恐慌",
            38.0,
            "恐慌",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[],
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        // 70% + 691/100000 = 70.7%，离 83% 还差 12.3pp
        assert!(r.contains("执行后风险资产"), "应给出执行后的总仓位：\n{r}");
        assert!(r.contains("仍低于目标"), "残差方向应写明：\n{r}");
    }

    #[test]
    #[allow(non_snake_case)]
    fn TLDR动作行使用精确金额与明细同口径() {
        // P3：动作行曾是"买入 ¥1300"（百位取整）而明细是 ¥1352.31，
        // 两数并存会让人怀疑哪个才是要执行的金额——动作行必须精确。
        let config = AppConfig::default_config();
        let mut p = plan(
            100_000.0,
            vec![leg("us_stocks", Some("偏离 +2.0pp 在带宽 ±4.0pp 内"))],
        );
        p.total_buy = 1352.31;
        // 可执行明细存在（买入腿有标的），TL;DR 才走"买入"分支；
        // 全空 items 属于无可执行标的引导，另行测试
        p.legs[0].items = vec![LegItem {
            asset_code: "QQQ".into(),
            asset_name: "纳指100".into(),
            amount: 1352.31,
            note: None,
            holding_days: None,
        }];
        let report = generate_report(
            &config,
            50.0,
            "中性",
            50.0,
            "中性",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[],
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        assert!(
            report.contains("1. 操作：买入 ¥1352.31"),
            "TL;DR 动作行应为精确金额，实际: {}",
            report
                .lines()
                .find(|l| l.contains("操作："))
                .unwrap_or("<未找到>")
        );
        // 卖出方向同样精确
        p.total_buy = 0.0;
        p.total_sell = 2202.00;
        p.legs[0].items = vec![LegItem {
            asset_code: "QQQ".into(),
            asset_name: "纳指100".into(),
            amount: -2202.00,
            note: None,
            holding_days: Some(365),
        }];
        let report = generate_report(
            &config,
            50.0,
            "中性",
            50.0,
            "中性",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[],
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        assert!(report.contains("1. 操作：卖出 ¥2202.00"));
    }

    #[test]
    fn 空标的池时引导建池而非给出无法执行的建议() {
        // 产品 C 批发现：空池 + 有现金 → 旧实现给出"操作：买入 ¥9400"，
        // 与 "¥0 无需交易" 的费用行自相矛盾。R1 把修正落到引擎：不可执行的
        // 买入腿金额清零并挂 NO_INSTRUMENT_REASON，报告只认这条原因。
        let config = AppConfig::default_config();
        let p = plan(
            100_000.0,
            vec![leg("us_stocks", Some(NO_INSTRUMENT_REASON))],
        );
        let report = generate_report(
            &config,
            22.0,
            "恐惧",
            22.0,
            "恐惧",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[], // 空标的池
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        let action = report
            .lines()
            .find(|l| l.contains("1. 操作："))
            .unwrap_or("<未找到>");
        assert!(
            action.contains("标的池为空") && action.contains("mns add"),
            "TL;DR 应引导建池，实际动作行: {}",
            action
        );
        assert!(
            !action.contains("买入"),
            "TL;DR 不得给出无法执行的动作金额，实际: {}",
            action
        );
        assert!(
            report.contains("预计费用：—（无可执行标的）"),
            "费用行应如实标注无可执行标的"
        );
    }

    #[test]
    fn 有持仓但目标类别缺资产时同样不给出无法执行的建议() {
        // items 全空的另一种形态：持仓存在，但要买入的类别下没有资产
        // （如只持有美股，恐贪走高后逆周期腿要买入却无标的可分摊）。
        let config = AppConfig::default_config();
        let p = plan(
            100_000.0,
            vec![leg("counter_cyclical", Some(NO_INSTRUMENT_REASON))],
        );
        let positions = vec![Position {
            id: 1,
            asset_code: "QQQ".into(),
            asset_name: "纳指100".into(),
            category: "us_stocks".into(),
            shares: 100.0,
            cost_price: 400.0,
            current_price: Some(500.0),
            first_buy_date: "2026-01-01".into(),
            updated_at: "2026-01-01".into(),
        }];
        let report = generate_report(
            &config,
            22.0,
            "恐惧",
            22.0,
            "恐惧",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &positions,
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        let action = report
            .lines()
            .find(|l| l.contains("1. 操作："))
            .unwrap_or("<未找到>");
        assert!(
            action.contains("目标类别下暂无可执行标的"),
            "TL;DR 应提示目标类别缺资产，实际: {}",
            action
        );
        assert!(!action.contains("买入"));
    }

    #[test]
    fn 部分类别缺标的时总额不含买不到的腿() {
        // 引擎级修正的端到端证据：只持有美股基金时，逆周期腿要补但没有标的。
        // report 的净买入不得含这笔钱，腿表要显示「不动作」+ 原因。
        let config = AppConfig::default_config();
        let positions = vec![Position {
            id: 1,
            asset_code: "QQQ".into(),
            asset_name: "纳指100".into(),
            category: "us_stocks".into(),
            shares: 0.0,
            cost_price: 0.0,
            current_price: Some(1.0),
            first_buy_date: "2020-01-01".into(),
            updated_at: "2020-01-01".into(),
        }];
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 31).unwrap();
        let p =
            crate::strategy::calculate_rebalance_plan(&config, 22.0, 100_000.0, &positions, today);
        let blocked: Vec<&str> = p
            .legs
            .iter()
            .filter(|l| l.amount == 0.0)
            .map(|l| l.category.as_str())
            .collect();
        assert_eq!(blocked.len(), 2, "缺少标的的两条腿应被清零");

        let report = generate_report(
            &config,
            22.0,
            "恐惧",
            22.0,
            "恐惧",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &positions,
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        let action = report
            .lines()
            .find(|l| l.contains("1. 操作："))
            .unwrap_or("<未找到>");
        assert!(
            action.contains(&format!("买入 ¥{:.2}", p.total_buy)),
            "动作金额应只含有标的的腿，实际: {}",
            action
        );
        assert!(
            action.contains(&format!("¥{:.2}", p.total_buy)),
            "动作金额应与 total_buy 同口径"
        );
        assert!(
            report.contains(NO_INSTRUMENT_REASON),
            "缺失标的的腿应在明细里给出原因"
        );
        assert!(
            report.matches("不动作").count() >= 2,
            "缺失标的的腿在腿表里应显示不动作"
        );
    }

    #[test]
    fn 决策与观察报告披露资产曲线追踪起点() {
        // C3：追踪说明让用户知道回撤曲线从哪天起算，此前无记录
        // 不会误以为曲线起点就是开户日。
        let config = AppConfig::default_config();
        let since = chrono::NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let p = plan(
            100_000.0,
            vec![leg("us_stocks", Some("偏离 +2.0pp 在带宽 ±4.0pp 内"))],
        );
        let report = generate_report(
            &config,
            50.0,
            "中性",
            50.0,
            "中性",
            "",
            None,
            None,
            None,
            None,
            100_000.0,
            &[],
            &p,
            &execution_for(&p),
            &[],
            &MonthActivity::default(),
            None,
            Some(since),
            &DayChange::default(),
        )
        .unwrap();
        assert!(
            report.contains("资产曲线自 2026-01-05 起每日追踪"),
            "决策报告的账户概览应披露追踪起点"
        );

        let signal = crate::signal::DecisionSignal {
            raw_score: 50.0,
            raw_zone: "中性".into(),
            smoothed_score: 50.0,
            smoothed_zone: "中性".into(),
            effective_score: 50.0,
            effective_zone: "中性".into(),
            confirmed: true,
            decision_day: false,
            report_kind: "观察",
            samples_used: 3,
            note: String::new(),
        };
        let obs = generate_observation_report(
            &config,
            &signal,
            100_000.0,
            &[],
            &ExecutionCard::default(),
            &MonthActivity::default(),
            None,
            Some(since),
            &DayChange::default(),
        )
        .unwrap();
        assert!(
            obs.contains("资产曲线自 2026-01-05 起每日追踪"),
            "观察报告的账户概览应披露追踪起点"
        );

        // 未启用（None）时不出现说明
        let obs2 = generate_observation_report(
            &config,
            &signal,
            100_000.0,
            &[],
            &ExecutionCard::default(),
            &MonthActivity::default(),
            None,
            None,
            &DayChange::default(),
        )
        .unwrap();
        assert!(!obs2.contains("资产曲线自"), "未启用追踪时不应有该说明");
    }

    #[test]
    fn 档位语义应如实披露不降低风险() {
        // 无档位：说明摆幅最大
        let mut c = AppConfig::default_config();
        c.apply_profile(crate::config::RiskProfile::Base);
        let report = make_report(&c);
        assert!(report.contains("无档位：目标仓位完全由你的曲线决定"));

        // 有档位：必须说明抬高常驻仓位、不降低风险
        c.apply_profile(crate::config::RiskProfile::Steady);
        let report = make_report(&c);
        assert!(
            report.contains("不降低风险"),
            "档位文案不得暗示'稳健'=更小回撤: {}",
            report.lines().find(|l| l.contains("档位会")).unwrap_or("")
        );
        assert!(report.contains("抬高常驻仓位"));
    }

    #[test]
    fn 同日重复运行追加而非覆盖() {
        let dir = std::env::temp_dir().join(format!("mns-report-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = AppConfig::default_config();
        config.settings.report_output_dir = dir.to_string_lossy().to_string();

        let p1 = save_report(&config, "第一份报告").unwrap();
        let content1 = std::fs::read_to_string(&p1).unwrap();
        assert!(content1.contains("第一份报告"));
        assert!(!content1.contains("追加运行"), "首次写入应为全新文件");

        let p2 = save_report(&config, "第二份报告").unwrap();
        assert_eq!(p1, p2, "同日应写入同一文件");
        let content2 = std::fs::read_to_string(&p2).unwrap();
        assert!(
            content2.contains("第一份报告") && content2.contains("第二份报告"),
            "两份内容都应保留，实际:\n{}",
            content2
        );
        assert!(content2.contains("追加运行"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 无动作原因不冒充带宽内() {
        // 空账户 → 注资提示，而不是“偏离在带宽内”
        let p = plan(0.0, vec![leg("us_stocks", None)]);
        assert!(matches!(no_action_reason(&p), NoAction::EmptyAccount));

        // 真在带宽内
        let p = plan(
            100_000.0,
            vec![leg("us_stocks", Some("偏离 +2.0pp 在带宽 ±4.0pp 内"))],
        );
        assert!(matches!(no_action_reason(&p), NoAction::InBand));

        // 金额低于最小交易额：如实归因
        let p = plan(
            300.0,
            vec![leg("us_stocks", Some("金额 ¥155 低于最小交易额"))],
        );
        match no_action_reason(&p) {
            NoAction::Blocked(legs) => {
                assert_eq!(legs.len(), 1);
                assert!(
                    legs[0]
                        .hold_reason
                        .as_deref()
                        .unwrap()
                        .contains("最小交易额")
                );
            }
            _ => panic!("应识别为规则阻塞"),
        }
    }

    #[test]
    fn 今日变化价格未更新时绝不打印零涨跌() {
        let change = DayChange {
            total: 9_691.86,
            prev_total: Some(9_500.0),
            prev_date: Some(chrono::NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()),
            legs: vec![LegDayChange {
                category_cn: "美股".into(),
                drift_pp: -6.8,
                prev_drift_pp: Some(-5.6),
            }],
            prices: vec![
                PriceDayChange {
                    code: "007605".into(),
                    name: "嘉实沪深300红利低波".into(),
                    latest: 1.3343,
                    previous: Some(1.3238),
                    prev_as_of: Some(chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()),
                    as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(),
                    updated_today: true,
                },
                PriceDayChange {
                    code: "018966".into(),
                    name: "汇添富纳斯达克100ETF".into(),
                    latest: 1.5,
                    previous: None,
                    prev_as_of: None,
                    as_of: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
                    updated_today: false,
                },
            ],
            expired_tasks: 1,
        };
        let text = render_day_change(&change);
        assert!(text.contains("【今日变化】"));
        assert!(text.contains("较 12-07"), "账户变化应带上次日期：\n{text}");
        assert!(
            text.contains("美股 -6.8pp（较上次 -1.2pp）"),
            "腿偏离应给出与上次的差：\n{text}"
        );
        assert!(
            text.contains("007605 嘉实沪深300红利低波 +0.79%（12-01 → 12-08）"),
            "跨期涨跌必须标出基准日，不能当成单日涨跌：\n{text}"
        );
        assert!(
            text.contains("018966 汇添富纳斯达克100ETF 价格未更新（最近 12-04）"),
            "未更新的价格必须写「价格未更新」，不能编 0.00%：\n{text}"
        );
        assert!(
            !text.contains("+0.00%") && !text.contains("-0.00%") && !text.contains("0.00%"),
            "任何情况下都不得出现 0.00% 假涨跌：\n{text}"
        );
        assert!(
            text.contains("1 条任务到期未处理"),
            "过期任务应在变化区出现一次：\n{text}"
        );
    }

    #[test]
    fn 今日变化首日不假装有对比() {
        let change = DayChange {
            total: 1_000.0,
            ..DayChange::default()
        };
        let text = render_day_change(&change);
        assert!(text.contains("首日记录，明日起可对比"), "{text}");
        assert!(!text.contains("较 "), "无历史时不能编造「较上次」：{text}");
    }
}
