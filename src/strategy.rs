use crate::config::AppConfig;
use crate::models::Position;
use chrono::NaiveDate;

/// 目标类别没有任何可买标的时，买入腿会被清零并挂上这条原因。
///
/// report、计划页、结论卡都认这一条常量来判断「这条腿的钱买不到东西」，
/// 而不是各自去看 `items.is_empty()`——同一件事三种写法，迟早会漂
/// （2026-11-11 复盘：CLI 报「买入 ¥148,700」、卡面却无标的可买）。
///
/// 这里**只存原因**，不存「去哪儿补」。CLI 的下一步是 `mns add`，GUI 的
/// 下一步是持仓页的「添加标的」按钮——把去处写进引擎常量，就会出现
/// 计划页自己写着「去计划页补齐」（那页根本没有添加标的入口）。
pub const NO_INSTRUMENT_REASON: &str = "目标类别暂无可买标的";

#[derive(Debug)]
pub struct RiskWarning {
    pub asset_code: String,
    pub asset_name: String,
    pub loss_ratio: f64,
    pub advice: RiskAdvice,
}

#[derive(Debug)]
pub enum RiskAdvice {
    ConsiderBuyMore,    // 恐慌环境下浮亏，可能是加仓机会
    ReviewFundamentals, // 中性环境下浮亏，审视基本面
    UrgentReview,       // 贪婪环境下浮亏，需要紧急审视
}

/// 检查风险警告（浮亏超 20%）
/// 改进：结合市场情绪给出差异化建议
pub fn check_risk_warnings(
    config: &AppConfig,
    score: f64,
    positions: &[Position],
) -> Vec<RiskWarning> {
    let mut warnings = Vec::new();
    for pos in positions {
        if pos.shares <= 0.0 || pos.cost_price <= 0.0 {
            continue;
        }
        if let Some(current) = pos.current_price {
            let ratio = current / pos.cost_price;
            if ratio < 0.8 {
                let advice = if score < config.thresholds.fear {
                    // 恐慌环境下浮亏，可能是加仓机会
                    RiskAdvice::ConsiderBuyMore
                } else if score < config.thresholds.neutral {
                    // 中性环境下浮亏，审视基本面
                    RiskAdvice::ReviewFundamentals
                } else {
                    // 贪婪环境下浮亏，需要紧急审视（别人赚钱你还在亏）
                    RiskAdvice::UrgentReview
                };
                warnings.push(RiskWarning {
                    asset_code: pos.asset_code.clone(),
                    asset_name: pos.asset_name.clone(),
                    loss_ratio: (1.0 - ratio) * 100.0,
                    advice,
                });
            }
        }
    }
    warnings
}

// ═══════════════════════════════════════════════════════════════
// 目标仓位 + 偏离带框架（与回测引擎同源）
//
// 设计锚点：始终对照"应该持有多少风险资产"，并只在偏离超过带宽时动作。
// 不用"花掉手上现金的百分之几"式买入——那会导致 (1) 连续恐慌期弹药
// 几何衰减；(2) 路径依赖——刚注资则买入金额被放大；(3) 无再平衡，
// 权重可无限漂移；(4) 仓位无上限。
// ═══════════════════════════════════════════════════════════════

/// 单腿调仓建议
#[derive(Debug)]
pub struct LegPlan {
    pub category: String,
    pub category_cn: String,
    /// 目标权重（占总资产 %）
    pub target_weight: f64,
    /// 当前权重（%，含本月新钱的计划口径）。
    ///
    /// 定投金额按这个分母算（新钱到账后的目标值才可比），所以字段保持原义；
    /// 展示「当前/偏离」时用 [`Self::actual_weight`]，避免同一天出现两个
    /// 互相矛盾的「当前权重」。
    pub current_weight: f64,
    /// 偏离（百分点，计划口径），正数为超配
    pub drift_pp: f64,
    /// 当前权重（%，实际总资产口径；与再平衡/执行卡同源）
    pub actual_weight: f64,
    /// 偏离（百分点，实际总资产口径），正数为超配
    pub actual_drift_pp: f64,
    /// 建议金额，正数买入、负数卖出、0 为不动作
    pub amount: f64,
    /// 不动作的原因（在带宽内、金额过小、未过最短持有期等）
    pub hold_reason: Option<String>,
    /// 该腿下的标的与建议分摊金额
    pub items: Vec<LegItem>,
}

#[derive(Debug, Clone)]
pub struct LegItem {
    pub asset_code: String,
    pub asset_name: String,
    pub amount: f64,
    pub note: Option<String>,
    /// 该标的最早买入至今的持有天数（卖出费用估算用；买入腿为 None）
    pub holding_days: Option<i64>,
}

#[derive(Debug)]
pub struct RebalancePlan {
    /// 风险资产目标总权重（%）
    pub target_risk_weight: f64,
    /// 风险资产当前总权重（%）
    pub current_risk_weight: f64,
    pub total_assets: f64,
    pub cash_balance: f64,
    pub band_pp: f64,
    pub legs: Vec<LegPlan>,
    /// 全部建议卖出金额合计（正数）
    pub total_sell: f64,
    /// 全部建议买入金额合计
    pub total_buy: f64,
    /// 现金不足导致买入被按比例缩减
    pub cash_constrained: bool,
}

impl RebalancePlan {
    pub fn net_direction(&self) -> &'static str {
        let net = self.total_buy - self.total_sell;
        if net > 0.01 {
            "净买入"
        } else if net < -0.01 {
            "净卖出"
        } else {
            "持仓不动"
        }
    }

    pub fn has_action(&self) -> bool {
        self.total_buy > 0.0 || self.total_sell > 0.0
    }

    /// 执行本次调仓后的风险资产权重（%）。
    ///
    /// 买入增加风险资产、卖出减少，现金池不参与，总资产因而不变。只对
    /// [`calculate_rebalance_plan`] 的结果有意义——月投计划的 `total_assets`
    /// 含本月新钱，口径不同。
    pub fn risk_weight_after_rebalance(&self) -> f64 {
        if self.total_assets <= 0.0 {
            return 0.0;
        }
        self.current_risk_weight + (self.total_buy - self.total_sell) / self.total_assets * 100.0
    }

    /// 按当前费率估算本次调仓的总费用（买入费 + 卖出费 + 阶梯赎回费）。
    ///
    /// 赎回费按各标的**最早买入日**估算持有天数，因此长期定投账户会低估
    /// 近期买入份额的赎回费——只作为量级参考，不做精确对账。
    pub fn estimated_fees(&self, costs: &crate::config::Costs) -> f64 {
        let mut total = 0.0;
        for leg in &self.legs {
            for item in &leg.items {
                if item.amount > 0.0 {
                    total += item.amount * costs.buy_rate();
                } else if item.amount < 0.0 {
                    let days = item.holding_days.unwrap_or(0);
                    total += -item.amount * costs.total_sell_rate(days);
                }
            }
        }
        total
    }
}

pub fn category_cn(category: &str) -> &'static str {
    match category {
        "us_stocks" => "美股",
        "cn_stocks" => "A股",
        "counter_cyclical" => "逆周期(黄金)",
        _ => "其他",
    }
}

/// 生成目标仓位调仓计划。
///
/// `today` 用于判断最短持有天数（规避国内基金惩罚性赎回费窗口）。
pub fn calculate_rebalance_plan(
    config: &AppConfig,
    score: f64,
    cash_balance: f64,
    positions: &[Position],
    today: NaiveDate,
) -> RebalancePlan {
    let categories = ["us_stocks", "cn_stocks", "counter_cyclical"];
    // 各腿占总资产的目标权重（已含风险资产总权重与腿内比例）
    let (tu, tc, tcc) = config.asset_target_weights(score);
    let leg_target = [tu, tc, tcc];
    let risk_w = config.target_weight_for(score) / 100.0;
    let band = config.rebalance.band_pp;
    let min_trade = config.rebalance.min_trade_amount;
    let min_hold = config.rebalance.min_holding_days_for_sell;

    // 空持仓时 .sum() 的浮点累加起点会留下 -0.0，"{:.1}" 打印成 "-0.0%"——
    // 加 0.0 归一化符号（-0.0 + 0.0 == 0.0，与 report.rs 账户概览同款处理）
    let holdings: f64 = positions
        .iter()
        .map(|p| p.market_value_or_cost())
        .sum::<f64>()
        + 0.0;
    let total = cash_balance + holdings;

    let mut legs: Vec<LegPlan> = Vec::new();
    let mut total_sell = 0.0;
    let mut buy_needs: Vec<(usize, f64)> = Vec::new();

    for (idx, cat) in categories.iter().enumerate() {
        let members: Vec<&Position> = positions.iter().filter(|p| p.category == *cat).collect();
        // 同上：空腿 -0.0 归一化，避免腿表格"当前 -0.0%"
        let current: f64 = members
            .iter()
            .map(|p| p.market_value_or_cost())
            .sum::<f64>()
            + 0.0;
        let target_value = total * leg_target[idx];
        let target_weight = leg_target[idx] * 100.0;
        let current_weight = if total > 0.0 {
            current / total * 100.0
        } else {
            0.0
        };
        let drift_pp = current_weight - target_weight;
        let actual_weight = if total > 0.0 {
            current / total * 100.0
        } else {
            0.0
        };
        let diff = current - target_value;

        let mut plan = LegPlan {
            category: cat.to_string(),
            category_cn: category_cn(cat).to_string(),
            target_weight,
            current_weight,
            drift_pp,
            actual_weight,
            actual_drift_pp: actual_weight - target_weight,
            amount: 0.0,
            hold_reason: None,
            items: Vec::new(),
        };

        if drift_pp.abs() <= band {
            plan.hold_reason = Some(format!("偏离 {:+.1}pp 在带宽 ±{:.1}pp 内", drift_pp, band));
        } else if diff.abs() < min_trade {
            plan.hold_reason = Some(format!("金额 ¥{:.0} 低于最小交易额", diff.abs()));
        } else if diff > 0.0 {
            // 超配 → 卖出。仅卖出已过最短持有期的标的
            let sellable: Vec<&&Position> = members
                .iter()
                .filter(|p| holding_days(p, today) >= min_hold)
                .collect();
            if sellable.is_empty() {
                plan.hold_reason = Some(format!(
                    "需减仓 ¥{:.0}，但持仓均未满 {} 天，卖出将触发惩罚性赎回费",
                    diff, min_hold
                ));
            } else {
                // 腿内等比例卖出：只对已过最短持有期的标的按**市值占比**分摊，
                // 不按浮盈排序——"优先卖盈利最多的"是处置效应，长期会系统性砍掉赢家。
                let sellable_mv: f64 = sellable.iter().map(|p| p.market_value_or_cost()).sum();
                let mut remaining = diff;
                if sellable_mv > 0.0 {
                    let ratio = (diff / sellable_mv).min(1.0);
                    for p in &sellable {
                        let mv = p.market_value_or_cost();
                        let take = (mv * ratio).min(remaining);
                        if take > 0.0 {
                            let days = holding_days(p, today);
                            plan.items.push(LegItem {
                                asset_code: p.asset_code.clone(),
                                asset_name: p.asset_name.clone(),
                                amount: -take,
                                note: Some(format!("持有{}天", days)),
                                holding_days: Some(days),
                            });
                            remaining -= take;
                        }
                    }
                }
                let sold = diff - remaining.max(0.0);
                plan.amount = -sold;
                total_sell += sold;
                if remaining > 1.0 {
                    plan.hold_reason =
                        Some(format!("剩余 ¥{:.0} 因可卖持仓不足未能减仓", remaining));
                }
            }
        } else {
            // 低配 → 买入，稍后受现金总额约束
            buy_needs.push((idx, -diff));
        }
        legs.push(plan);
    }

    // 买入预算 = 现金 + 卖出回收
    let available = cash_balance + total_sell;
    let need_sum: f64 = buy_needs.iter().map(|(_, v)| v).sum();
    let budget = available.min(need_sum);
    let cash_constrained = need_sum > available + 0.01;
    let mut total_buy = 0.0;

    for (idx, need) in &buy_needs {
        let amount = if need_sum > 0.0 {
            budget * (need / need_sum)
        } else {
            0.0
        };
        let leg = &mut legs[*idx];
        if amount < min_trade {
            leg.hold_reason = Some(if cash_constrained {
                format!("需加仓 ¥{:.0}，可用资金不足", need)
            } else {
                format!("金额 ¥{:.0} 低于最小交易额", amount)
            });
            continue;
        }

        // 腿内分摊：排除高浮亏个股，宽基指数不排除
        let members: Vec<&Position> = positions
            .iter()
            .filter(|p| p.category == leg.category)
            .collect();
        let items = split_within_leg(&members, amount, config.settings.max_contrarian_weight);
        if items.is_empty() {
            // 腿级金额算得出来，不代表买得到：该类别一个标的都没有（空池，
            // 或用户刚加的新类别）。这个数报出去就是一条无法执行的建议，
            // 还会混进 report 的净买入总额，让 CLI 与结论卡各说各话。
            // 清零 + 挂原因，三处界面自动同源。
            leg.amount = 0.0;
            leg.hold_reason = Some(NO_INSTRUMENT_REASON.to_owned());
            continue;
        }
        leg.amount = amount;
        leg.items = items;
        total_buy += amount;

        if cash_constrained {
            leg.hold_reason = Some(format!("需 ¥{:.0}，受可用资金限制按比例缩减", need));
        }
    }

    RebalancePlan {
        target_risk_weight: risk_w * 100.0,
        current_risk_weight: if total > 0.0 {
            holdings / total * 100.0
        } else {
            0.0
        },
        total_assets: total,
        cash_balance,
        band_pp: band,
        legs,
        total_sell,
        total_buy,
        cash_constrained,
    }
}

/// 生成月度定投计划：**只买不卖**。
///
/// 分配规则：
/// - 有新钱先补低配腿，按缺口占比重分配；
/// - 所有腿都达标后，剩余金额按目标权重分配（维持配置，而不是追高）。
///
/// 可执行性：目标类别没有任何标的时，该腿金额清零并挂
/// [`NO_INSTRUMENT_REASON`]——`total_buy` 只累计**可执行**金额，因此可能小于
/// 月投入。缺口不挪给别的腿（否则等于拿缺标的类别的预算去追另一类，配置会漂），
/// 由调用方提示「留在现金」。标的齐备时各腿之和仍等于月投入。
pub fn calculate_monthly_plan(
    config: &AppConfig,
    score: f64,
    cash_balance: f64,
    positions: &[Position],
    monthly: f64,
) -> RebalancePlan {
    let categories = ["us_stocks", "cn_stocks", "counter_cyclical"];
    let (tu, tc, tcc) = config.asset_target_weights(score);
    let leg_target = [tu, tc, tcc];
    let risk_w = config.target_weight_for(score) / 100.0;
    // 同上：空持仓时 -0.0 归一化，避免计划行"当前 -0.0%"
    let holdings: f64 = positions
        .iter()
        .map(|p| p.market_value_or_cost())
        .sum::<f64>()
        + 0.0;
    // 新钱到账后的总资产口径
    let total = cash_balance + holdings + monthly;
    // 实际总资产口径：只用于展示「当前权重/偏离」，与再平衡、执行卡同源。
    let total_now = cash_balance + holdings;

    let mut legs: Vec<LegPlan> = Vec::new();
    let mut deficits = Vec::new();
    let mut deficit_sum = 0.0;

    for (idx, cat) in categories.iter().enumerate() {
        let members: Vec<&Position> = positions.iter().filter(|p| p.category == *cat).collect();
        // 同上：空腿 -0.0 归一化，避免腿表格"当前 -0.0%"
        let current: f64 = members
            .iter()
            .map(|p| p.market_value_or_cost())
            .sum::<f64>()
            + 0.0;
        let target_value = total * leg_target[idx];
        let current_weight = if total > 0.0 {
            current / total * 100.0
        } else {
            0.0
        };
        let deficit = (target_value - current).max(0.0);
        let actual_weight = if total_now > 0.0 {
            current / total_now * 100.0
        } else {
            0.0
        };
        deficit_sum += deficit;
        deficits.push(deficit);
        legs.push(LegPlan {
            category: cat.to_string(),
            category_cn: category_cn(cat).to_string(),
            target_weight: leg_target[idx] * 100.0,
            current_weight,
            drift_pp: current_weight - leg_target[idx] * 100.0,
            actual_weight,
            actual_drift_pp: actual_weight - leg_target[idx] * 100.0,
            amount: 0.0,
            hold_reason: None,
            items: Vec::new(),
        });
    }

    let mut total_buy = 0.0;
    for (idx, leg) in legs.iter_mut().enumerate() {
        let amount = if monthly <= 0.0 {
            0.0
        } else if deficit_sum >= monthly {
            monthly * deficits[idx] / deficit_sum
        } else {
            // 缺口全部补齐，剩余按目标权重分配
            let share = if risk_w > 0.0 {
                leg_target[idx] / risk_w
            } else {
                0.0
            };
            deficits[idx] + (monthly - deficit_sum) * share
        };

        if amount <= 0.0 {
            leg.hold_reason = Some("本月无需买入".to_string());
            continue;
        }
        let members: Vec<&Position> = positions
            .iter()
            .filter(|p| p.category == leg.category)
            .collect();
        let mut items = split_within_leg(&members, amount, config.settings.max_contrarian_weight);
        if items.is_empty() {
            // 与再平衡同一条根因（R1 应修③）：这条腿的钱买不到东西，报出去
            // 就是一条无法执行的建议。清零 + 挂原因，合计只算可执行金额。
            // 缺口不挪给别的腿——那等于拿缺标的类别的预算去追另一类，配置会漂。
            leg.hold_reason = Some(NO_INSTRUMENT_REASON.to_owned());
            continue;
        }
        annotate_daily_cap(&mut items, &leg.category, config);
        if deficits[idx] <= 0.0 {
            leg.hold_reason = Some("已达标，按目标权重分配新钱".to_string());
        }
        leg.amount = amount;
        leg.items = items;
        total_buy += amount;
    }

    RebalancePlan {
        target_risk_weight: risk_w * 100.0,
        current_risk_weight: if total > 0.0 {
            holdings / total * 100.0
        } else {
            0.0
        },
        total_assets: total,
        cash_balance,
        band_pp: config.rebalance.band_pp,
        legs,
        total_sell: 0.0,
        total_buy,
        cash_constrained: false,
    }
}

/// 执行卡的一条腿：本月真正要买的钱从哪来、买多少。
#[derive(Debug, Clone)]
pub struct ExecutionLeg {
    pub category: String,
    pub category_cn: String,
    pub target_weight: f64,
    /// 实际总资产口径的当前权重（%）
    pub actual_weight: f64,
    /// 实际总资产口径的偏离（百分点）
    pub drift_pp: f64,
    /// 本月执行买入金额（可执行；缺失标的/到目标截断后）
    pub amount: f64,
    /// 其中「先补回带宽边缘」的部分
    pub edge_amount: f64,
    /// 其中「剩余新钱按计划分配」的部分
    pub plan_amount: f64,
    pub items: Vec<LegItem>,
    /// 为什么是这个数：未补到边缘 / 其余缺口留到下月 / 已到位 / 缺标的
    pub note: Option<String>,
}

/// 本月执行卡：唯一口径的「本月 500 怎么分」。
///
/// 规则（确定性，可复算，不改信号/目标/卖出规则）：
/// 1. 预算 = min(月投入, 可用现金)，现金不够时封顶并写明差额；
/// 2. 低于带宽下沿的腿先补到**带宽边缘**（不是补到目标）；
/// 3. 边缘合计超过预算时，从最大缺口向下补满，余量写「留到下月」，不按比例稀释；
/// 4. 剩余预算只在**低于目标**的腿之间按实际总资产口径的缺口比例分配；
///    已到目标的腿标「已到位」，多出的钱留现金（不按含本月新钱的分母维持权重）；
/// 5. 合成后超过目标值的部分砍掉，计入「未分配」，保证 sum(各腿) + 未分配 = 预算；
/// 6. 高于带宽的腿只给卖出提示，不进本月买入合计。
///
/// 边缘补足**不受** `min_trade_amount` 约束：它只是同一笔月投的内部分配，
/// 不增加交易次数；受约束会让这条规则在本账户几乎永远不触发。
#[derive(Debug, Clone, Default)]
pub struct ExecutionCard {
    /// 本月预算（`config.cashflow.monthly`），**不是剩余可投**。
    ///
    /// 补记历史（`mns buy --date`）是独立动作，不占本月预算、不进这张卡；
    /// 本月已执行多少由 `report::MonthActivity` 单独披露。这样 11 月补记之后，
    /// 12 月的卡仍然是 ¥500，不会被历史补记吃成 0。
    pub monthly: f64,
    /// min(月投入, 现金)：本月最多能投多少
    pub budget: f64,
    pub cash: f64,
    pub total_assets: f64,
    pub band_pp: f64,
    pub legs: Vec<ExecutionLeg>,
    /// 可执行买入合计
    pub total_buy: f64,
    /// 没分配出去的钱（留现金），与 `total_buy` 一起等于 `budget`
    pub unallocated: f64,
    /// 未分配的人话（已到位 / 缺口留到下月 / 缺标的 / 现金封顶）
    pub unallocated_note: Option<String>,
    /// 现金不足月投入时少投的金额
    pub cash_shortfall: f64,
    /// 再平衡诊断：回到目标所需买入（不是今日执行额）
    pub diagnostic_buy: f64,
    /// 再平衡诊断：需确认的卖出合计
    pub diagnostic_sell: f64,
    pub sell_note: Option<String>,
}

impl ExecutionCard {
    /// 按买入费率估算执行卡的申购费（只算买入腿）。
    pub fn estimated_fees(&self, costs: &crate::config::Costs) -> f64 {
        self.total_buy * costs.buy_rate()
    }

    /// 诊断金额里，本月执行卡实际覆盖的部分。
    ///
    /// 只算**低于带宽**的腿：这些才是再平衡诊断要求补的；带宽内的腿不参与
    /// 诊断，它们的本月买入也不算「覆盖缺口」。展示层用它回答「¥659 里
    /// 本月补了多少」，避免把总买入额误当成缺口覆盖。
    pub fn diagnostic_covered(&self) -> f64 {
        self.legs
            .iter()
            .filter(|leg| leg.drift_pp < -self.band_pp)
            .map(|leg| leg.amount.max(0.0))
            .sum()
    }
}

pub fn execution_card(
    config: &AppConfig,
    score: f64,
    cash: f64,
    positions: &[Position],
    monthly: f64,
    today: NaiveDate,
) -> ExecutionCard {
    let categories = ["us_stocks", "cn_stocks", "counter_cyclical"];
    // 卖出诊断仍由再平衡规则给（只提示、不进合计），顺带拿到同一份目标/偏离。
    let rebalance = calculate_rebalance_plan(config, score, cash, positions, today);
    let total = rebalance.total_assets;
    let band = rebalance.band_pp;
    let monthly = monthly.max(0.0);
    let budget = monthly.min(cash.max(0.0));
    let cash_shortfall = (monthly - budget).max(0.0);

    let mut values = [0.0f64; 3];
    for (i, cat) in categories.iter().enumerate() {
        values[i] = positions
            .iter()
            .filter(|p| p.category == *cat)
            .map(|p| p.market_value_or_cost())
            .sum::<f64>()
            + 0.0;
    }

    let mut legs: Vec<ExecutionLeg> = rebalance
        .legs
        .iter()
        .map(|leg| ExecutionLeg {
            category: leg.category.clone(),
            category_cn: leg.category_cn.clone(),
            target_weight: leg.target_weight,
            actual_weight: leg.actual_weight,
            drift_pp: leg.actual_drift_pp,
            amount: 0.0,
            edge_amount: 0.0,
            plan_amount: 0.0,
            items: Vec::new(),
            note: None,
        })
        .collect();

    // 1) 低于带宽下沿的腿：先算出「回到边缘」还差多少，按缺口从大到小补。
    let mut edges: Vec<(usize, f64)> = legs
        .iter()
        .enumerate()
        .filter_map(|(i, leg)| {
            if leg.drift_pp >= -band {
                return None;
            }
            let edge_value = (leg.target_weight - band) / 100.0 * total;
            let need = (edge_value - values[i]).max(0.0);
            (need > 0.01).then_some((i, need))
        })
        .collect();
    edges.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut remaining = budget;
    for &(i, need) in &edges {
        if remaining <= 0.01 {
            legs[i].note = Some(format!("其余缺口 ¥{:.0} 留到下月", need));
            continue;
        }
        let alloc = need.min(remaining);
        legs[i].edge_amount = alloc;
        remaining -= alloc;
        if alloc + 0.01 < need {
            legs[i].note = Some(format!("未补到边缘，缺口 ¥{:.0} 留到下月", need - alloc));
        }
    }

    // 2) 剩余新钱只在**低于目标**的腿之间按缺口比例分配（实际总资产口径）。
    //    已到目标的腿「已到位」，不再买入——不按含本月新钱的分母维持权重。
    let remainder = remaining.max(0.0);
    let mut unallocated = 0.0;
    if remainder > 0.01 {
        let mut deficits: Vec<(usize, f64)> = legs
            .iter()
            .enumerate()
            .filter_map(|(i, leg)| {
                if leg.drift_pp >= 0.0 {
                    return None;
                }
                let target_value = leg.target_weight / 100.0 * total;
                let need = (target_value - values[i] - leg.edge_amount).max(0.0);
                (need > 0.01).then_some((i, need))
            })
            .collect();
        deficits.sort_by(|a, b| b.1.total_cmp(&a.1));
        let deficit_sum: f64 = deficits.iter().map(|(_, need)| *need).sum();
        if deficit_sum <= 0.01 {
            unallocated += remainder;
        } else if deficit_sum <= remainder {
            for (i, need) in &deficits {
                legs[*i].plan_amount = *need;
            }
            unallocated += remainder - deficit_sum;
        } else {
            for (i, need) in &deficits {
                legs[*i].plan_amount = remainder * *need / deficit_sum;
            }
        }
    }

    // 3) 合成 + 到目标截断（防浮点/边缘叠加越界）。目标按**实际总资产**：
    //    已到目标的腿不再买，避免把「维持权重」误当成「今天要补」。
    let mut total_buy = 0.0;
    for (i, leg) in legs.iter_mut().enumerate() {
        let cap = (leg.target_weight / 100.0 * total - values[i]).max(0.0);
        let mut amount = leg.edge_amount + leg.plan_amount;
        if amount > cap {
            let excess = amount - cap;
            unallocated += excess;
            amount = cap;
            // 截断先砍「剩余分配」，再砍边缘，保证展示的「补边 + 计划」
            // 仍逐位加得回这条腿的买入额。
            let plan_cut = excess.min(leg.plan_amount);
            leg.plan_amount -= plan_cut;
            leg.edge_amount = (amount - leg.plan_amount).max(0.0);
        }
        if amount <= 0.01 {
            leg.amount = 0.0;
            leg.edge_amount = 0.0;
            leg.plan_amount = 0.0;
            if leg.note.is_none() {
                leg.note = Some(if leg.drift_pp >= 0.0 {
                    "已到位".to_string()
                } else {
                    "带宽内，本月不补".to_string()
                });
            }
            continue;
        }
        let members: Vec<&Position> = positions
            .iter()
            .filter(|p| p.category == leg.category)
            .collect();
        let mut items = split_within_leg(&members, amount, config.settings.max_contrarian_weight);
        if items.is_empty() {
            unallocated += amount;
            leg.amount = 0.0;
            leg.edge_amount = 0.0;
            leg.plan_amount = 0.0;
            leg.note = Some(NO_INSTRUMENT_REASON.to_owned());
            continue;
        }
        annotate_daily_cap(&mut items, &leg.category, config);
        leg.amount = amount;
        leg.items = items;
        total_buy += amount;
    }

    // 未分配必须说人话：到目标就说已到位，别说「未分配 ¥X」。
    let unallocated_note = if monthly <= 0.0 {
        Some("未设置月投入金额".to_string())
    } else if budget <= 0.01 {
        Some(format!(
            "现金不足，本月无法执行（计划 ¥{:.0}，可用 ¥{:.2}）",
            monthly, cash
        ))
    } else if unallocated > 0.01 {
        if legs.iter().all(|leg| leg.drift_pp >= 0.0) {
            Some(format!("本月无需再投，剩余 ¥{:.0} 留现金", unallocated))
        } else if cash_shortfall > 0.01 {
            Some(format!(
                "现金封顶：计划 ¥{:.0}，可用 ¥{:.2}，剩余 ¥{:.0} 留到下月",
                monthly, cash, unallocated
            ))
        } else if legs
            .iter()
            .any(|leg| leg.note.as_deref() == Some(NO_INSTRUMENT_REASON))
        {
            Some(format!(
                "标的未覆盖的 ¥{:.0} 留在现金，补齐标的后继续",
                unallocated
            ))
        } else if legs.iter().any(|leg| leg.drift_pp >= 0.0) {
            // 原月投算法会把新钱按目标权重分给已到目标的腿（避免被新钱稀释），
            // 但执行卡不为「维持权重」加仓：这部分留现金，并说清是哪条腿。
            let reached: Vec<&str> = legs
                .iter()
                .filter(|leg| leg.drift_pp >= 0.0)
                .map(|leg| leg.category_cn.as_str())
                .collect();
            Some(format!(
                "剩余 ¥{:.0} 留现金（{}已到位，不再买入）",
                unallocated,
                reached.join("、")
            ))
        } else {
            Some(format!("本月剩余 ¥{:.0} 留现金，缺口留到下月", unallocated))
        }
    } else {
        None
    };

    let sell_legs: Vec<String> = rebalance
        .legs
        .iter()
        .filter(|leg| leg.amount < -0.01)
        .map(|leg| format!("{} ¥{:.0}", leg.category_cn, -leg.amount))
        .collect();
    let sell_note = (!sell_legs.is_empty()).then(|| {
        format!(
            "需你确认的卖出 {}（再平衡诊断，不进本月执行）",
            sell_legs.join("、")
        )
    });

    ExecutionCard {
        monthly,
        budget,
        cash,
        total_assets: total,
        band_pp: band,
        legs,
        total_buy,
        unallocated,
        unallocated_note,
        cash_shortfall,
        diagnostic_buy: rebalance.total_buy,
        diagnostic_sell: rebalance.total_sell,
        sell_note,
    }
}

fn holding_days(p: &Position, today: NaiveDate) -> i64 {
    NaiveDate::parse_from_str(&p.first_buy_date, "%Y-%m-%d")
        .ok()
        .map(|d| (today - d).num_days())
        .unwrap_or(0)
}

/// 档位切换的量化影响（供 `mns config profile` 切换前预告，纯计算便于测试）。
///
/// 切换档位会立即重锚目标仓位——这是产品自身"反冲击"机制（带宽/平滑/确认）
/// 管不到的盲区，用户应在按下开关前看到它将引发的调仓规模。
#[derive(Debug)]
pub struct ProfileSwitchImpact {
    /// 旧档位在当前决策分数下的风险资产目标权重（%）
    pub old_target: f64,
    /// 新档位在当前决策分数下的风险资产目标权重（%）
    pub new_target: f64,
    /// 当前实际风险资产权重（%）
    pub current_risk: f64,
    /// 新目标与当前权重的偏离（百分点，正数需买入）
    pub drift_pp: f64,
    /// 偏离是否在新带宽内（无需动作）
    pub in_band: bool,
    /// "买入" / "卖出" / "不动作"
    pub direction: &'static str,
    /// 预计调仓金额（补齐到目标，与 calculate_rebalance_plan 同口径）
    pub est_amount: f64,
}

pub fn profile_switch_impact(
    old: &AppConfig,
    new: &AppConfig,
    score: f64,
    cash: f64,
    positions: &[Position],
) -> ProfileSwitchImpact {
    let old_target = old.target_weight_for(score);
    let new_target = new.target_weight_for(score);
    // 空持仓时 f64 的 .sum() 返回 -0.0，"{:.1}" 会打印成 "-0.0%"——加 0.0 归一化
    // （与 report.rs 的账户概览同款处理）
    let holdings: f64 = positions
        .iter()
        .map(|p| p.market_value_or_cost())
        .sum::<f64>()
        + 0.0;
    let total = cash + holdings;
    let current_risk = if total > 0.0 {
        holdings / total * 100.0
    } else {
        0.0
    };
    let drift_pp = new_target - current_risk;
    let band = new.rebalance.band_pp;
    let in_band = total <= 0.0 || drift_pp.abs() <= band;
    let est_amount = if in_band {
        0.0
    } else {
        drift_pp.abs() / 100.0 * total
    };
    ProfileSwitchImpact {
        old_target,
        new_target,
        current_risk,
        drift_pp,
        in_band,
        direction: if in_band {
            "不动作"
        } else if drift_pp > 0.0 {
            "买入"
        } else {
            "卖出"
        },
        est_amount,
    }
}

/// 场外 QDII 的每日限购是**单只单日**约束，不是单腿：一只基金一天最多买
/// 到上限，金额超出时只能在建议里写清楚要分几天，不改金额、不挪预算。
///
/// 只在场外腿生效：`us_stocks` 走 QDII 联接通道，A 股/黄金走 cn_feeder
/// （默认上限 0 = 不限）。文案是事实陈述，不写「限购未取到」这类猜测。
fn annotate_daily_cap(items: &mut [LegItem], category: &str, config: &AppConfig) {
    let cap = match category {
        "us_stocks" => config.channels.qdii_feeder.daily_subscription_cap,
        _ => config.channels.cn_feeder.daily_subscription_cap,
    };
    if cap <= 0.0 {
        return;
    }
    for item in items {
        if item.amount > cap + 0.005 {
            let days = (item.amount / cap).ceil() as i64;
            item.note = Some(format!(
                "单只单日限购 ¥{:.0}：¥{:.0} 需分 {} 天买入",
                cap, item.amount, days
            ));
        }
    }
}

/// 腿内分摊：逆向加权（浮亏者多分），但对**个股**的深度浮亏做排除，
/// 宽基指数/ETF 不排除——指数下跌 30% 正是逆向策略应加仓的时点，
/// 旧逻辑把"个股基本面恶化"的规则错误地套用到了宽基上。
fn split_within_leg(members: &[&Position], amount: f64, max_weight: f64) -> Vec<LegItem> {
    if members.is_empty() || amount <= 0.0 {
        return Vec::new();
    }
    let eligible: Vec<&&Position> = members
        .iter()
        .filter(|p| {
            let deep_loss = p.absolute_return().map(|r| r <= -0.30).unwrap_or(false);
            !(deep_loss && !is_broad_index(&p.asset_name, &p.asset_code))
        })
        .collect();
    let pool: Vec<&&Position> = if eligible.is_empty() {
        members.iter().collect()
    } else {
        eligible
    };

    let weights: Vec<f64> = pool
        .iter()
        .map(|p| match p.current_price {
            Some(cur) if cur > 0.0 && p.cost_price > 0.0 => {
                (p.cost_price / cur).max(1.0).min(max_weight)
            }
            _ => 1.0,
        })
        .collect();
    let sum: f64 = weights.iter().sum();
    pool.iter()
        .zip(&weights)
        .map(|(p, w)| LegItem {
            asset_code: p.asset_code.clone(),
            asset_name: p.asset_name.clone(),
            amount: if sum > 0.0 {
                amount * (w / sum)
            } else {
                amount / pool.len() as f64
            },
            note: None,
            holding_days: None,
        })
        .collect()
}

/// 把一组金额取整到分，并把舍入差额（±0.01）落到绝对值最大的那一项上。
///
/// 界面会分别打印标的明细和腿合计；各自独立四舍五入会出现
/// `165.26 + 162.21 = 327.47 ≠ 327.48`。这里先把每项取到分，再把差额补到
/// 最大项，保证 `sum(明细) == 腿合计取整后` 逐位成立。
pub fn rounded_amounts(values: &[f64], total: f64) -> Vec<f64> {
    let mut out: Vec<f64> = values
        .iter()
        .map(|value| (value * 100.0).round() / 100.0)
        .collect();
    if out.is_empty() {
        return out;
    }
    let target = (total * 100.0).round() / 100.0;
    let sum: f64 = out.iter().sum();
    let diff = ((target - sum) * 100.0).round() / 100.0;
    if diff.abs() >= 0.005 {
        if let Some(index) = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map(|(index, _)| index)
        {
            out[index] = ((out[index] + diff) * 100.0).round() / 100.0;
        }
    }
    out
}

/// 粗略判断是否为宽基指数/ETF（用于区分"指数下跌"与"个股基本面恶化"）
pub fn is_broad_index(name: &str, code: &str) -> bool {
    const KEYWORDS: [&str; 14] = [
        "指数",
        "ETF",
        "etf",
        "沪深300",
        "中证",
        "上证",
        "创业板",
        "科创",
        "纳斯达克",
        "纳指",
        "标普",
        "500",
        "红利",
        "联接",
    ];
    KEYWORDS
        .iter()
        .any(|k| name.contains(k) || code.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 31).unwrap()
    }

    fn pos(
        code: &str,
        name: &str,
        cat: &str,
        shares: f64,
        cost: f64,
        cur: f64,
        first: &str,
    ) -> Position {
        Position {
            id: 1,
            asset_code: code.to_string(),
            asset_name: name.to_string(),
            category: cat.to_string(),
            shares,
            cost_price: cost,
            current_price: Some(cur),
            first_buy_date: first.to_string(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn 空池不给无法执行的买入金额() {
        let c = AppConfig::default_config();
        let p = calculate_rebalance_plan(&c, 20.0, 100_000.0, &[], today());
        assert_eq!(p.target_risk_weight, 85.0);
        assert_eq!(p.current_risk_weight, 0.0);
        // assert_eq 抓不住 -0.0（IEEE 里 -0.0 == 0.0），必须显式查符号：
        // 空持仓时 .sum() 的浮点累加会留下 -0.0，"{:.1}" 打印成 "-0.0%"
        assert!(
            p.current_risk_weight.is_sign_positive(),
            "当前权重符号应为正零，实际 {:?}",
            p.current_risk_weight
        );
        assert!(
            p.legs.iter().all(|l| l.current_weight.is_sign_positive()),
            "腿级当前权重符号应为正零（表格里不得出现 -0.0%）"
        );
        // 一个标的都没有时，腿级目标金额不是"可执行建议"：清零并说明原因，
        // 否则 report 的净买入总额会含一笔买不到的钱。
        assert_eq!(p.total_buy, 0.0);
        assert!(!p.has_action());
        assert!(p.legs.iter().all(|l| l.amount == 0.0));
        assert!(
            p.legs
                .iter()
                .all(|l| l.hold_reason.as_deref() == Some(NO_INSTRUMENT_REASON)),
            "空池的腿必须挂上「暂无可买标的」原因"
        );
    }

    #[test]
    fn 只有部分类别有标的时只为有标的的腿报金额() {
        // 标的存在、份额还是 0（刚 add 未买）也算可执行：不能把「还没买」
        // 误判成「买不到」。另外两条没有标的的腿必须清零，不进总额。
        let c = AppConfig::default_config();
        let positions = vec![pos(
            "QQQ",
            "纳指ETF",
            "us_stocks",
            0.0,
            0.0,
            1.0,
            "2020-01-01",
        )];
        let p = calculate_rebalance_plan(&c, 20.0, 100_000.0, &positions, today());

        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        assert!(us.amount > 0.0, "有标的的腿应给出金额");
        assert!(!us.items.is_empty(), "有标的的腿应分摊到具体标的");
        assert!(us.hold_reason.is_none());

        for leg in p.legs.iter().filter(|l| l.category != "us_stocks") {
            assert_eq!(leg.amount, 0.0, "{}腿没有标的，不应报金额", leg.category_cn);
            assert_eq!(leg.hold_reason.as_deref(), Some(NO_INSTRUMENT_REASON));
        }
        // 总额只含有标的的腿
        let legs_sum: f64 = p.legs.iter().map(|l| l.amount).sum();
        assert!((p.total_buy - legs_sum).abs() < 0.01);
        assert!(p.total_buy < 85_000.0, "无标的的腿不应计入总额");
    }

    #[test]
    fn 偏离在带宽内应不动作() {
        let c = AppConfig::default_config();
        // 中性目标 60%，构造刚好 60% 风险资产
        let positions = vec![
            pos("QQQ", "纳指ETF", "us_stocks", 330.0, 1.0, 1.0, "2020-01-01"),
            pos("DIV", "红利ETF", "cn_stocks", 150.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "AU",
                "黄金ETF",
                "counter_cyclical",
                120.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let p = calculate_rebalance_plan(&c, 50.0, 400.0, &positions, today());
        assert!(!p.has_action(), "应无动作, legs={:?}", p.legs);
        assert!(p.legs.iter().all(|l| l.hold_reason.is_some()));
    }

    #[test]
    fn 极度贪婪应减仓且按市值等比例卖出() {
        let c = AppConfig::default_config();
        // 满仓风险资产，极度贪婪目标仅 35%
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 1000.0, 1.0, 2.0, "2020-01-01"), // 市值 2000, +100%
            pos("B", "纳指联接", "us_stocks", 1000.0, 1.0, 1.1, "2020-01-01"), // 市值 1100, +10%
        ];
        let p = calculate_rebalance_plan(&c, 90.0, 0.0, &positions, today());
        assert!(p.total_sell > 0.0);
        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        assert_eq!(
            us.items.len(),
            2,
            "两只都应被卖出，而不是只砍赢家: {:?}",
            us.items
        );
        // 卖出金额应与市值成比例（2000 : 1100）
        let a = us.items.iter().find(|i| i.asset_code == "A").unwrap();
        let b = us.items.iter().find(|i| i.asset_code == "B").unwrap();
        let ratio = (-a.amount) / (-b.amount);
        assert!(
            (ratio - 2000.0 / 1100.0).abs() < 0.02,
            "应按市值等比例卖出，实际比例 {:.3}",
            ratio
        );
    }

    #[test]
    fn 浮盈差异大时仍按市值比例卖出() {
        let mut c = AppConfig::default_config();
        c.rebalance.band_pp = 0.0;
        c.rebalance.min_holding_days_for_sell = 0;
        // 同为美股，A 翻三倍、B 只涨 5%，目标权重把美股压到低配
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 1000.0, 1.0, 3.0, "2020-01-01"), // 3000
            pos("B", "标普ETF", "us_stocks", 1000.0, 1.0, 1.05, "2020-01-01"), // 1050
        ];
        let p = calculate_rebalance_plan(&c, 90.0, 0.0, &positions, today());
        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        let a = us.items.iter().find(|i| i.asset_code == "A").unwrap();
        let b = us.items.iter().find(|i| i.asset_code == "B").unwrap();
        let ratio = (-a.amount) / (-b.amount);
        assert!(
            (ratio - 3000.0 / 1050.0).abs() < 0.02,
            "收益率差距不应影响卖出比例，实际 {:.3}",
            ratio
        );
    }

    #[test]
    fn 未满最短持有期的标的不参与等比例卖出() {
        let mut c = AppConfig::default_config();
        c.rebalance.min_holding_days_for_sell = 30;
        let positions = vec![
            pos(
                "OLD",
                "纳指ETF",
                "us_stocks",
                1000.0,
                1.0,
                2.0,
                "2020-01-01",
            ),
            pos(
                "NEW",
                "纳指联接",
                "us_stocks",
                1000.0,
                1.0,
                2.0,
                "2026-07-30",
            ),
        ];
        let p = calculate_rebalance_plan(&c, 90.0, 0.0, &positions, today());
        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        assert_eq!(us.items.len(), 1);
        assert_eq!(us.items[0].asset_code, "OLD");
        assert!(us.items[0].holding_days.unwrap() >= 30);
    }

    #[test]
    fn 费用估算包含买入费与阶梯赎回费() {
        let c = AppConfig::default_config();
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 1000.0, 1.0, 2.0, "2020-01-01"),
            pos("B", "红利ETF", "cn_stocks", 100.0, 1.0, 1.0, "2026-07-15"),
        ];
        let p = calculate_rebalance_plan(&c, 90.0, 5_000.0, &positions, today());
        let fees = p.estimated_fees(&c.costs);
        assert!(fees > 0.0, "有交易就应有费用估算");
        // 买入费 0.12%、A 已持有多年（免赎回费，只剩卖出 0.05%）
        let expected_buy = p.total_buy * 0.0012;
        let expected_sell_a = 2000.0f64.min(p.total_sell) * 0.0005;
        assert!(
            (fees - (expected_buy + expected_sell_a)).abs() < 1.0,
            "费用 {:.2} 与预期 {:.2} 不符",
            fees,
            expected_buy + expected_sell_a
        );
    }

    #[test]
    fn 定投计划各腿金额之和等于月投入() {
        let c = AppConfig::default_config();
        let positions = vec![
            pos("QQQ", "纳指ETF", "us_stocks", 100.0, 1.0, 1.0, "2020-01-01"),
            pos("DIV", "红利ETF", "cn_stocks", 100.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "GLD",
                "黄金ETF",
                "counter_cyclical",
                100.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let p = calculate_monthly_plan(&c, 50.0, 1_000.0, &positions, 3_000.0);
        let sum: f64 = p.legs.iter().map(|l| l.amount).sum();
        assert!((sum - 3000.0).abs() < 0.01, "各腿之和应等于月投入: {}", sum);
        assert!(p.legs.iter().all(|l| l.amount >= 0.0), "定投只买不卖");
        assert_eq!(p.total_sell, 0.0);
        assert!((p.total_buy - 3000.0).abs() < 0.01);
        // 低配腿应分到更多钱
        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        let cc = p
            .legs
            .iter()
            .find(|l| l.category == "counter_cyclical")
            .unwrap();
        assert!(us.amount > cc.amount);
    }

    #[test]
    fn 定投缺标的的腿不给金额且合计只算可执行部分() {
        // 产品 B 批：计划页是用户「照着买」的主路径。只持有美股基金时，
        // 逆周期腿算得出 ¥101 却一条标的都没有——这个数不能报，否则用户
        // 拿着钱买不到东西，同屏的结论卡却说「该类别暂无可买标的」。
        let c = AppConfig::default_config();
        let positions = vec![pos(
            "QQQ",
            "纳指ETF",
            "us_stocks",
            100.0,
            1.0,
            1.0,
            "2020-01-01",
        )];
        let monthly = 3_000.0;
        let p = calculate_monthly_plan(&c, 22.0, 1_000.0, &positions, monthly);

        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        assert!(us.amount > 0.0, "有标的的腿应给金额");
        assert!(!us.items.is_empty());

        for leg in p.legs.iter().filter(|l| l.category != "us_stocks") {
            assert_eq!(leg.amount, 0.0, "{}腿没有标的，不应报金额", leg.category_cn);
            assert_eq!(
                leg.hold_reason.as_deref(),
                Some(NO_INSTRUMENT_REASON),
                "{}腿应挂上补齐标的的指引",
                leg.category_cn
            );
            assert!(leg.items.is_empty());
        }
        let legs_sum: f64 = p.legs.iter().map(|l| l.amount).sum();
        assert!(
            (p.total_buy - legs_sum).abs() < 0.01,
            "合计应等于可执行腿之和"
        );
        assert!(
            p.total_buy < monthly,
            "合计应小于月投入（缺口留在现金）: {}",
            p.total_buy
        );
    }

    #[test]
    fn 定投在所有腿达标后按目标权重分配() {
        let c = AppConfig::default_config();
        // 极度贪婪时目标仅 35%，现金充裕 → 所有腿都无需补缺
        let positions = vec![
            pos(
                "QQQ",
                "纳指ETF",
                "us_stocks",
                40_000.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
            pos(
                "DIV",
                "红利ETF",
                "cn_stocks",
                40_000.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
            pos(
                "GLD",
                "黄金ETF",
                "counter_cyclical",
                40_000.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let p = calculate_monthly_plan(&c, 90.0, 1_000_000.0, &positions, 3_000.0);
        let sum: f64 = p.legs.iter().map(|l| l.amount).sum();
        assert!((sum - 3000.0).abs() < 0.01, "各腿之和应等于月投入: {}", sum);
    }

    #[test]
    fn 未满最短持有期不应建议卖出() {
        let mut c = AppConfig::default_config();
        c.rebalance.min_holding_days_for_sell = 30;
        // 昨天刚买入，极度贪婪本应减仓
        let positions = vec![pos(
            "A",
            "纳指ETF",
            "us_stocks",
            1000.0,
            1.0,
            2.0,
            "2026-07-30",
        )];
        let p = calculate_rebalance_plan(&c, 90.0, 0.0, &positions, today());
        assert_eq!(p.total_sell, 0.0, "应因惩罚性赎回费窗口而不卖");
        let us = p.legs.iter().find(|l| l.category == "us_stocks").unwrap();
        assert!(us.hold_reason.as_ref().unwrap().contains("惩罚性"));
    }

    #[test]
    fn 买入受可用现金约束时应按比例缩减() {
        let c = AppConfig::default_config();
        // 美股昨日刚买入（卖出被最短持有期封锁），其余两腿低配，现金很少
        // → 需买入金额将超过可用资金。
        // A股/逆周期各放一个份额为 0 的标的（刚 add 未买，可执行）：否则这两
        // 条腿会被「暂无可买标的」清零，`buy <= 10_000` 就成了一恒真断言，
        // 测不到「按比例缩减」这件事。
        let positions = vec![
            pos(
                "A",
                "纳指ETF",
                "us_stocks",
                100_000.0,
                1.0,
                1.0,
                "2026-07-30",
            ),
            pos("DIV", "红利ETF", "cn_stocks", 0.0, 0.0, 1.0, "2020-01-01"),
            pos(
                "GLD",
                "黄金ETF",
                "counter_cyclical",
                0.0,
                0.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let p = calculate_rebalance_plan(&c, 50.0, 10_000.0, &positions, today());
        assert_eq!(p.total_sell, 0.0, "美股未满持有期不应卖出");
        assert!(p.cash_constrained, "应标记为受资金约束");
        let buy: f64 = p.legs.iter().map(|l| l.amount.max(0.0)).sum();
        assert!(
            (buy - 10_000.0).abs() < 1.0,
            "可用现金应被足额分配（按缺口比例缩减），实际买入 {:.2}",
            buy
        );
        assert!((p.total_buy - buy).abs() < 0.01, "总额应等于各腿之和");
        // 每条有标的的腿都应有可执行明细，且都挂了缩减原因
        for leg in p.legs.iter().filter(|l| l.amount > 0.0) {
            assert!(!leg.items.is_empty(), "{}腿应有可执行明细", leg.category_cn);
            assert!(
                leg.hold_reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("受可用资金限制"),
                "{}腿应披露缩减原因",
                leg.category_cn
            );
        }
    }

    #[test]
    fn 标的齐备时应买到目标仓位() {
        // happy path：空仓 + 三腿各有一个标的（份额 0，刚 add 未买）→ 钱应
        // 按腿目标权重分完，且总额等于目标风险仓位对应的金额。
        let c = AppConfig::default_config();
        let positions = vec![
            pos("QQQ", "纳指ETF", "us_stocks", 0.0, 0.0, 1.0, "2020-01-01"),
            pos("DIV", "红利ETF", "cn_stocks", 0.0, 0.0, 1.0, "2020-01-01"),
            pos(
                "GLD",
                "黄金ETF",
                "counter_cyclical",
                0.0,
                0.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let p = calculate_rebalance_plan(&c, 20.0, 100_000.0, &positions, today());
        assert_eq!(p.target_risk_weight, 85.0);
        assert!(!p.cash_constrained, "现金充足不应缩减");
        assert!(
            (p.total_buy - 85_000.0).abs() < 1.0,
            "应买到目标仓位约 8.5 万，实际 {:.2}",
            p.total_buy
        );
        let legs_sum: f64 = p.legs.iter().map(|l| l.amount).sum();
        assert!((legs_sum - p.total_buy).abs() < 0.01);

        // 各腿金额应按腿目标权重分配（目标权重已是占总资产的百分比）
        let total_assets = p.total_assets;
        for leg in &p.legs {
            let expected = total_assets * leg.target_weight / 100.0;
            assert!(
                (leg.amount - expected).abs() < 1.0,
                "{}腿应约 ¥{:.2}，实际 ¥{:.2}",
                leg.category_cn,
                expected,
                leg.amount
            );
            assert!(!leg.items.is_empty(), "{}腿应有可执行明细", leg.category_cn);
            assert!(
                leg.hold_reason.is_none(),
                "{}腿不应有阻碍原因",
                leg.category_cn
            );
        }
    }

    #[test]
    fn 卖出回收资金应计入买入预算() {
        let c = AppConfig::default_config();
        // 美股严重超配、现金为零 → 卖美股的钱应能买其他腿。
        // A股给一个份额为 0 的标的（刚 add 未买），否则该腿没有可买对象，
        // 引擎会按「暂无可买标的」清零，这笔钱就无处可去。
        let positions = vec![
            pos(
                "A",
                "纳指ETF",
                "us_stocks",
                100_000.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
            pos("DIV", "红利ETF", "cn_stocks", 0.0, 0.0, 1.0, "2020-01-01"),
        ];
        let p = calculate_rebalance_plan(&c, 50.0, 0.0, &positions, today());
        assert!(p.total_sell > 0.0, "美股应减仓");
        assert!(p.total_buy > 0.0, "卖出回收应能支持其他腿买入");
        assert!(
            p.total_buy <= p.total_sell + 0.01,
            "买入不应超过回收金额: buy={} sell={}",
            p.total_buy,
            p.total_sell
        );
    }

    #[test]
    fn 宽基指数深度浮亏不应被排除加仓() {
        // 这是对旧规则的修正：指数跌30%正是该买的时候
        let members = vec![pos(
            "510880",
            "红利ETF",
            "cn_stocks",
            100.0,
            2.0,
            1.2,
            "2020-01-01",
        )];
        let refs: Vec<&Position> = members.iter().collect();
        let items = split_within_leg(&refs, 10_000.0, 2.0);
        assert_eq!(items.len(), 1, "宽基指数应仍可加仓");
        assert!((items[0].amount - 10_000.0).abs() < 1e-6);
    }

    #[test]
    fn 个股深度浮亏应被排除加仓() {
        let members = vec![
            pos(
                "600519",
                "某白酒股份",
                "cn_stocks",
                100.0,
                2.0,
                1.2,
                "2020-01-01",
            ), // -40%
            pos(
                "510880",
                "红利ETF",
                "cn_stocks",
                100.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let refs: Vec<&Position> = members.iter().collect();
        let items = split_within_leg(&refs, 10_000.0, 2.0);
        assert_eq!(items.len(), 1, "个股深亏应被排除");
        assert_eq!(items[0].asset_code, "510880");
    }

    #[test]
    fn 宽基识别() {
        assert!(is_broad_index("嘉实沪深300红利低波动ETF联接A", "007605"));
        assert!(is_broad_index("华安纳斯达克100", "040046"));
        assert!(is_broad_index("红利ETF华泰柏瑞", "510880"));
        assert!(!is_broad_index("某白酒股份", "600519"));
    }

    #[test]
    fn 目标仓位应随情绪单调不增() {
        let c = AppConfig::default_config();
        let mut prev = f64::INFINITY;
        for score in [10.0, 35.0, 50.0, 60.0, 80.0] {
            let p = calculate_rebalance_plan(&c, score, 100_000.0, &[], today());
            assert!(
                p.target_risk_weight <= prev,
                "情绪{}目标仓位不应升高",
                score
            );
            prev = p.target_risk_weight;
        }
    }

    #[test]
    fn 档位切换预告_更进取档位应预告买入() {
        let mut old = AppConfig::default_config();
        old.apply_profile(crate::config::RiskProfile::Steady);
        let mut new = old.clone();
        new.apply_profile(crate::config::RiskProfile::Aggressive);
        // 恐慌期（score 30，默认曲线 fear=75）：
        // steady(0.4) 目标 = 40+0.6×75 = 85；aggressive(0.8) 目标 = 40+0.2×75 = 95
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 500.0, 1.0, 1.0, "2020-01-01"),
            pos("B", "红利ETF", "cn_stocks", 300.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "C",
                "黄金ETF",
                "counter_cyclical",
                200.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ]; // 风险资产 1000 + 现金 1000 → current 50%
        let impact = profile_switch_impact(&old, &new, 30.0, 1_000.0, &positions);
        assert!((impact.old_target - 85.0).abs() < 1e-9);
        assert!((impact.new_target - 95.0).abs() < 1e-9);
        assert!((impact.current_risk - 50.0).abs() < 1e-9);
        assert_eq!(impact.direction, "买入");
        assert!((impact.est_amount - 0.45 * 2000.0).abs() < 1e-9);
    }

    #[test]
    fn 档位切换预告_偏离在带宽内不动作() {
        let mut c = AppConfig::default_config();
        c.apply_profile(crate::config::RiskProfile::Steady);
        let mut new = c.clone();
        new.apply_profile(crate::config::RiskProfile::Balanced);
        // score 90（极度贪婪，曲线 extreme_greed=35）：
        // steady(0.4) 目标 = 40+0.6×35 = 61%；balanced(0.6) 目标 = 60+0.4×35 = 74%
        // current 构造为 72% → 新档位偏离 +2pp < 带宽 4pp → 无需动作
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 720.0, 1.0, 1.0, "2020-01-01"),
            pos("B", "红利ETF", "cn_stocks", 0.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "C",
                "黄金ETF",
                "counter_cyclical",
                0.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ]; // 风险 720 + 现金 280 → current 恰为 72%
        let impact = profile_switch_impact(&c, &new, 90.0, 280.0, &positions);
        assert!((impact.new_target - 74.0).abs() < 1e-9);
        assert!(impact.in_band, "偏离 {:+.1}pp 应在带宽内", impact.drift_pp);
        assert_eq!(impact.direction, "不动作");
        assert_eq!(impact.est_amount, 0.0);
    }

    #[test]
    fn 档位切换预告_切到无档位在贪婪期预告卖出() {
        let mut old = AppConfig::default_config();
        old.apply_profile(crate::config::RiskProfile::Steady);
        let mut new = old.clone();
        new.apply_profile(crate::config::RiskProfile::Base);
        // score 90：steady 目标 61%，无档位目标 = 曲线原样 35%
        let positions = vec![
            pos("A", "纳指ETF", "us_stocks", 650.0, 1.0, 1.0, "2020-01-01"),
            pos("B", "红利ETF", "cn_stocks", 390.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "C",
                "黄金ETF",
                "counter_cyclical",
                260.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ]; // 风险 1300 + 现金 700 → current 65%
        let impact = profile_switch_impact(&old, &new, 90.0, 700.0, &positions);
        assert!((impact.old_target - 61.0).abs() < 1e-9);
        assert!(
            (impact.new_target - 35.0).abs() < 1e-9,
            "无档位贪婪目标应为曲线原样 35"
        );
        assert_eq!(impact.direction, "卖出");
        assert!((impact.est_amount - 0.30 * 2000.0).abs() < 1e-9);
    }

    #[test]
    fn 定投与再平衡的目标风险仓位严格相等且偏离按含新钱口径差() {
        let c = AppConfig::default_config();
        let positions = vec![
            pos(
                "QQQ",
                "纳指ETF",
                "us_stocks",
                1_000.0,
                1.0,
                1.2,
                "2020-01-01",
            ),
            pos(
                "DIV",
                "红利ETF",
                "cn_stocks",
                2_000.0,
                1.0,
                0.9,
                "2020-01-01",
            ),
            pos(
                "GLD",
                "黄金ETF",
                "counter_cyclical",
                500.0,
                1.0,
                1.4,
                "2020-01-01",
            ),
        ];
        let (cash, monthly, score) = (5_000.0, 3_000.0, 37.0);

        let rebalance = calculate_rebalance_plan(&c, score, cash, &positions, today());
        let monthly_plan = calculate_monthly_plan(&c, score, cash, &positions, monthly);

        // 同一分数、同一份配置：目标风险仓位必须逐位相等，不能「差不多」。
        assert_eq!(
            rebalance.target_risk_weight,
            monthly_plan.target_risk_weight
        );

        let holdings: f64 = positions
            .iter()
            .map(|p| p.market_value_or_cost())
            .sum::<f64>()
            + 0.0;
        let total_now = cash + holdings;
        let total_with_new = total_now + monthly;
        assert!((rebalance.total_assets - total_now).abs() < 1e-9);
        assert!((monthly_plan.total_assets - total_with_new).abs() < 1e-9);

        // 定投的偏离必须按「含本月新钱」的分母算，否则页面上的当前/偏离
        // 与买入金额用的不是同一个总资产。
        for leg in &monthly_plan.legs {
            let current: f64 = positions
                .iter()
                .filter(|p| p.category == leg.category)
                .map(|p| p.market_value_or_cost())
                .sum::<f64>()
                + 0.0;
            let expected = current / total_with_new * 100.0 - leg.target_weight;
            assert!(
                (leg.drift_pp - expected).abs() < 1e-9,
                "{} 的定投偏离应按含新钱总资产计，实际 {:.6} 预期 {:.6}",
                leg.category_cn,
                leg.drift_pp,
                expected
            );
        }

        // 两套口径的差值只来自分母：同一笔持仓在新钱口径下的偏离
        // = current × (1/含新钱总资产 − 1/当前总资产) × 100。
        for leg in &rebalance.legs {
            let monthly_leg = monthly_plan
                .legs
                .iter()
                .find(|l| l.category == leg.category)
                .unwrap();
            let current: f64 = positions
                .iter()
                .filter(|p| p.category == leg.category)
                .map(|p| p.market_value_or_cost())
                .sum::<f64>()
                + 0.0;
            let expected_delta = current * (1.0 / total_with_new - 1.0 / total_now) * 100.0;
            assert!(
                (monthly_leg.drift_pp - leg.drift_pp - expected_delta).abs() < 1e-9,
                "{} 的口径差应只来自分母，实际 {:.6} 预期 {:.6}",
                leg.category_cn,
                monthly_leg.drift_pp - leg.drift_pp,
                expected_delta
            );
        }
    }

    #[test]
    fn 定投展示权重用实际总资产口径() {
        let c = AppConfig::default_config();
        let positions = vec![pos(
            "QQQ",
            "纳指ETF",
            "us_stocks",
            1_000.0,
            1.0,
            1.0,
            "2020-01-01",
        )];
        let cash = 9_000.0;
        let monthly = 3_000.0;
        let plan = calculate_monthly_plan(&c, 37.0, cash, &positions, monthly);

        let holdings: f64 = positions
            .iter()
            .map(|p| p.market_value_or_cost())
            .sum::<f64>()
            + 0.0;
        let total_now = cash + holdings;
        for leg in &plan.legs {
            let current: f64 = positions
                .iter()
                .filter(|p| p.category == leg.category)
                .map(|p| p.market_value_or_cost())
                .sum::<f64>();
            let expected = current / total_now * 100.0;
            assert!(
                (leg.actual_weight - expected).abs() < 1e-9,
                "{} 的展示权重必须用实际总资产分母，实际 {:.6} 预期 {:.6}",
                leg.category_cn,
                leg.actual_weight,
                expected
            );
            assert!(
                (leg.actual_drift_pp - (expected - leg.target_weight)).abs() < 1e-9,
                "{} 的展示偏离必须与展示权重同源",
                leg.category_cn
            );
        }
    }

    #[test]
    fn 缺标的腿在两条计划链路中的结论一致() {
        let c = AppConfig::default_config();
        let positions = vec![pos(
            "QQQ",
            "纳指ETF",
            "us_stocks",
            1_000.0,
            1.0,
            1.0,
            "2020-01-01",
        )];
        let rebalance = calculate_rebalance_plan(&c, 20.0, 100_000.0, &positions, today());
        let monthly_plan = calculate_monthly_plan(&c, 20.0, 100_000.0, &positions, 3_000.0);

        for category in ["cn_stocks", "counter_cyclical"] {
            let rebalance_leg = rebalance
                .legs
                .iter()
                .find(|l| l.category == category)
                .unwrap();
            let monthly_leg = monthly_plan
                .legs
                .iter()
                .find(|l| l.category == category)
                .unwrap();
            assert_eq!(rebalance_leg.amount, 0.0, "{} 再平衡不应报金额", category);
            assert_eq!(monthly_leg.amount, 0.0, "{} 定投不应报金额", category);
            assert_eq!(
                rebalance_leg.hold_reason.as_deref(),
                Some(NO_INSTRUMENT_REASON),
                "{} 再平衡应挂缺标的指引",
                category
            );
            assert_eq!(
                monthly_leg.hold_reason.as_deref(),
                Some(NO_INSTRUMENT_REASON),
                "{} 定投应挂缺标的指引",
                category
            );
            assert!(rebalance_leg.items.is_empty());
            assert!(monthly_leg.items.is_empty());
        }

        // 两条链路的合计都只累计可执行部分，结论才能互相搬。
        let rebalance_sum: f64 = rebalance.legs.iter().map(|l| l.amount).sum();
        let monthly_sum: f64 = monthly_plan.legs.iter().map(|l| l.amount).sum();
        assert!((rebalance.total_buy - rebalance_sum).abs() < 0.01);
        assert!((monthly_plan.total_buy - monthly_sum).abs() < 0.01);
    }

    #[test]
    fn 无路径依赖_相同权重下建议与现金规模无关() {
        // 旧框架下"买入=现金的百分比"，刚注资会放大买入金额；
        // 新框架的目标是权重，故同一权重状态下建议方向应一致。
        let c = AppConfig::default_config();
        let mk = |scale: f64| {
            vec![
                pos(
                    "A",
                    "纳指ETF",
                    "us_stocks",
                    550.0 * scale,
                    1.0,
                    1.0,
                    "2020-01-01",
                ),
                pos(
                    "B",
                    "红利ETF",
                    "cn_stocks",
                    250.0 * scale,
                    1.0,
                    1.0,
                    "2020-01-01",
                ),
                pos(
                    "C",
                    "黄金ETF",
                    "counter_cyclical",
                    200.0 * scale,
                    1.0,
                    1.0,
                    "2020-01-01",
                ),
            ]
        };
        // 两个规模不同但权重结构相同的组合（风险资产 100%，目标 60%）
        // 规模取足够大，避免最小交易额门槛干扰比例比较
        let p1 = calculate_rebalance_plan(&c, 50.0, 0.0, &mk(100.0), today());
        let p2 = calculate_rebalance_plan(&c, 50.0, 0.0, &mk(1000.0), today());
        // 卖出占总资产比例应相同
        let r1 = p1.total_sell / p1.total_assets;
        let r2 = p2.total_sell / p2.total_assets;
        assert!((r1 - r2).abs() < 1e-9, "{} vs {}", r1, r2);
    }

    #[test]
    fn qdii限购按单只基金标注而不是整条腿() {
        let mut c = AppConfig::default_config();
        c.channels.qdii_feeder.daily_subscription_cap = 500.0;
        // 一只美股联接基金独占整条腿的预算，必然超过单只单日上限。
        let positions = vec![pos(
            "018966",
            "纳指联接",
            "us_stocks",
            100.0,
            1.0,
            1.0,
            "2020-01-01",
        )];
        let plan = calculate_monthly_plan(&c, 20.0, 100_000.0, &positions, 3_000.0);
        let leg = plan
            .legs
            .iter()
            .find(|leg| leg.category == "us_stocks")
            .expect("应有美股腿");
        let item = leg.items.first().expect("美股腿应买得到标的");
        assert!(item.amount > 500.0, "金额应超过单只上限：{}", item.amount);
        let note = item.note.as_deref().unwrap_or_default();
        assert!(
            note.contains("单只单日限购 ¥500") && note.contains("需分"),
            "应标注单只单日上限与拆分天数，实际：{note}"
        );

        // A 股场外通道限额为 0（不限），不得被 QDII 上限误伤。
        let positions = vec![pos(
            "007605",
            "沪深300红利",
            "cn_stocks",
            100.0,
            1.0,
            1.0,
            "2020-01-01",
        )];
        let plan = calculate_monthly_plan(&c, 20.0, 100_000.0, &positions, 3_000.0);
        let leg = plan
            .legs
            .iter()
            .find(|leg| leg.category == "cn_stocks")
            .unwrap();
        assert!(leg.items.iter().all(|item| item.note.is_none()));
    }

    #[test]
    fn 腿金额合计始终等于可执行预算() {
        // 单测锁守恒：各腿金额之和 = total_buy，且按缺口从大到小补满，
        // 不做按比例稀释（Wave 3 执行卡沿用同一定义）。
        let c = AppConfig::default_config();
        let positions = vec![
            pos("A", "A股ETF", "cn_stocks", 1_000.0, 1.0, 1.0, "2020-01-01"),
            pos(
                "B",
                "黄金ETF",
                "counter_cyclical",
                200.0,
                1.0,
                1.0,
                "2020-01-01",
            ),
        ];
        let plan = calculate_monthly_plan(&c, 20.0, 100_000.0, &positions, 3_000.0);
        let sum: f64 = plan
            .legs
            .iter()
            .filter(|leg| leg.hold_reason.as_deref() != Some(NO_INSTRUMENT_REASON))
            .map(|leg| leg.amount)
            .sum();
        assert!(
            (sum - plan.total_buy).abs() < 1e-9,
            "{sum} vs {}",
            plan.total_buy
        );
    }

    // ── 执行卡（P0-6）：顺序、守恒、缺口文案、不受 min_trade ──

    fn card_case(
        config: &AppConfig,
        score: f64,
        total: f64,
        drifts: [f64; 3],
    ) -> (f64, Vec<Position>) {
        let (tu, tc, tcc) = config.asset_target_weights(score);
        let targets = [tu, tc, tcc];
        let cats = ["us_stocks", "cn_stocks", "counter_cyclical"];
        let names = ["美股ETF", "A股ETF", "黄金ETF"];
        let codes = ["US", "CN", "CC"];
        let mut positions = Vec::new();
        let mut holdings = 0.0;
        for i in 0..3 {
            let value = (targets[i] * 100.0 + drifts[i]) / 100.0 * total;
            if value <= 0.0 {
                continue;
            }
            holdings += value;
            // shares=100，价格=市值/100，使 market_value 精确等于 value
            positions.push(pos(
                codes[i],
                names[i],
                cats[i],
                100.0,
                1.0,
                value / 100.0,
                "2020-01-01",
            ));
        }
        (total - holdings, positions)
    }

    fn assert_conserved(card: &ExecutionCard) {
        let sum: f64 = card.legs.iter().map(|leg| leg.amount).sum();
        assert!(
            (sum + card.unallocated - card.budget).abs() < 1e-6,
            "各腿 {sum} + 未分配 {} 应等于预算 {}",
            card.unallocated,
            card.budget
        );
        assert!(
            (sum - card.total_buy).abs() < 1e-6,
            "total_buy 应与各腿之和一致"
        );
    }

    #[test]
    fn 执行卡先补边缘再分配剩余且总额守恒() {
        let c = AppConfig::default_config();
        let score = 50.0;
        // 美股低于带宽下沿 2pp（band=4 → 缺口 6pp），其余腿在带宽内。
        let (cash, positions) = card_case(&c, score, 10_000.0, [-6.0, -1.0, 1.0]);
        let card = execution_card(&c, score, cash, &positions, 500.0, today());
        let us = card
            .legs
            .iter()
            .find(|l| l.category == "us_stocks")
            .unwrap();
        let edge = (6.0 - c.rebalance.band_pp) / 100.0 * 10_000.0;
        assert!(
            (us.edge_amount - edge).abs() < 1e-6,
            "先把美股补回带宽边缘 ¥{edge}，实际 {}",
            us.edge_amount
        );
        assert!(
            us.amount > us.edge_amount + 1.0,
            "剩余新钱应继续分到美股：amount {} > edge {}",
            us.amount,
            us.edge_amount
        );
        assert!((card.budget - 500.0).abs() < 1e-9);
        assert_conserved(&card);
    }

    #[test]
    fn 明细取整后必须加得回腿合计() {
        // 真实 12-08 数据：各自四舍五入是 165.26 + 162.21 = 327.47，
        // 与腿合计 327.48 差 1 分。差额补到最大项。
        let rounded = rounded_amounts(&[165.26, 162.21], 327.48);
        assert_eq!(rounded, vec![165.27, 162.21]);
        let sum: f64 = rounded.iter().sum();
        assert!((sum - 327.48).abs() < 1e-9, "{sum}");

        // 明细本身已经对得齐时不动。
        let exact = rounded_amounts(&[100.0, 50.0], 150.0);
        assert_eq!(exact, vec![100.0, 50.0]);
        // 空明细不生成假数据。
        assert!(rounded_amounts(&[], 0.0).is_empty());
    }

    #[test]
    fn 执行卡剩余只分给低于目标的腿且总额守恒() {
        // 合并规则第 3 条：剩余按**实际总资产口径**的缺口比例分配，已到目标的
        // 腿「已到位」不再买入，不按含本月新钱的分母维持权重。
        let c = AppConfig::default_config();
        let score = 50.0;
        let (cash, positions) = card_case(&c, score, 10_000.0, [-6.0, -1.0, 1.0]);
        let card = execution_card(&c, score, cash, &positions, 500.0, today());
        let get = |cat: &str| card.legs.iter().find(|l| l.category == cat).unwrap();
        // 美股：边缘 (6-4)% × 10000 = 200，剩余缺口 400；A股缺口 100；黄金超目标不参与。
        let us = get("us_stocks");
        let cn = get("cn_stocks");
        let cc = get("counter_cyclical");
        assert!((us.edge_amount - 200.0).abs() < 1e-6, "{}", us.edge_amount);
        assert!((us.plan_amount - 240.0).abs() < 1e-6, "{}", us.plan_amount);
        assert!((cn.plan_amount - 60.0).abs() < 1e-6, "{}", cn.plan_amount);
        assert_eq!(cc.plan_amount, 0.0, "已到目标的腿不参与剩余分配");
        assert_eq!(cc.amount, 0.0);
        assert_eq!(cc.note.as_deref(), Some("已到位"));
        // 合计必须正好等于预算，不能因为「不维持权重」而少投。
        assert!((card.total_buy - card.budget).abs() < 1e-6);
        assert_conserved(&card);
    }

    #[test]
    fn 边缘缺口超过预算时从大到小补满并写明留到下月() {
        let c = AppConfig::default_config();
        let score = 50.0;
        // 三条腿都低于带宽下沿，缺口 4pp/3pp/2pp，合计超过预算 500。
        let (cash, positions) = card_case(&c, score, 10_000.0, [-8.0, -7.0, -6.0]);
        let card = execution_card(&c, score, cash, &positions, 500.0, today());
        let get = |cat: &str| card.legs.iter().find(|l| l.category == cat).unwrap();
        let us = get("us_stocks");
        let cn = get("cn_stocks");
        let cc = get("counter_cyclical");
        assert!(
            (us.amount - 400.0).abs() < 1e-6,
            "最大缺口先补满：{}",
            us.amount
        );
        assert!(
            (cn.amount - 100.0).abs() < 1e-6,
            "余额只够部分：{}",
            cn.amount
        );
        assert!((cc.amount - 0.0).abs() < 1e-6, "预算已用完：{}", cc.amount);
        assert!(
            cn.note
                .as_deref()
                .unwrap_or_default()
                .contains("未补到边缘")
                && cn.note.as_deref().unwrap_or_default().contains("留到下月"),
            "部分补足应写明未补到边缘：{:?}",
            cn.note
        );
        assert!(
            cc.note.as_deref().unwrap_or_default().contains("其余缺口"),
            "没分到预算的腿应写明其余缺口留到下月：{:?}",
            cc.note
        );
        assert_conserved(&card);
    }

    #[test]
    fn 边缘补足不受最小交易额约束() {
        let mut c = AppConfig::default_config();
        c.rebalance.min_trade_amount = 100_000.0;
        let score = 50.0;
        let (cash, positions) = card_case(&c, score, 10_000.0, [-6.0, -1.0, 1.0]);
        let card = execution_card(&c, score, cash, &positions, 500.0, today());
        let us = card
            .legs
            .iter()
            .find(|l| l.category == "us_stocks")
            .unwrap();
        assert!(
            us.edge_amount > 100.0,
            "边缘补足是同一笔月投的内部分配，不该被 min_trade 拦掉：{}",
            us.edge_amount
        );
        assert_conserved(&card);
    }

    #[test]
    fn 全部到位时写明本月无需再投并留现金() {
        let c = AppConfig::default_config();
        let score = 50.0;
        let (cash, positions) = card_case(&c, score, 10_000.0, [0.0, 0.0, 0.0]);
        let card = execution_card(&c, score, cash, &positions, 500.0, today());
        assert!((card.total_buy - 0.0).abs() < 1e-6, "到目标不应再买");
        assert!((card.unallocated - 500.0).abs() < 1e-6);
        let note = card.unallocated_note.as_deref().unwrap_or_default();
        assert!(
            note.contains("本月无需再投") && note.contains("留现金"),
            "未分配必须说人话，实际：{note}"
        );
        assert!(
            card.legs
                .iter()
                .all(|leg| leg.note.as_deref() == Some("已到位")),
            "每条腿都应标已到位：{:?}",
            card.legs.iter().map(|l| l.note.clone()).collect::<Vec<_>>()
        );
        assert_conserved(&card);
    }

    #[test]
    fn 缺标的的钱留在现金而不是消失() {
        let c = AppConfig::default_config();
        let score = 50.0;
        // 美股低于带宽，但持仓池里没有美股标的。
        let (cash, positions) = card_case(&c, score, 10_000.0, [0.0, 0.0, 0.0]);
        let mut positions = positions;
        positions.retain(|p| p.category != "us_stocks");
        let card = execution_card(&c, score, cash + 2_000.0, &positions, 500.0, today());
        assert_conserved(&card);
        let us = card
            .legs
            .iter()
            .find(|l| l.category == "us_stocks")
            .unwrap();
        assert_eq!(us.note.as_deref(), Some(NO_INSTRUMENT_REASON));
        assert!(
            card.unallocated_note
                .as_deref()
                .unwrap_or_default()
                .contains("补齐标的后继续"),
            "缺标的的未分配要能指导下一步：{:?}",
            card.unallocated_note
        );
    }

    #[test]
    fn 现金不足月投入时按现金封顶() {
        let c = AppConfig::default_config();
        let score = 50.0;
        let (_, positions) = card_case(&c, score, 10_000.0, [-6.0, -1.0, 1.0]);
        let card = execution_card(&c, score, 120.0, &positions, 500.0, today());
        assert!((card.budget - 120.0).abs() < 1e-9);
        assert!((card.cash_shortfall - 380.0).abs() < 1e-9);
        assert_conserved(&card);
    }
}
