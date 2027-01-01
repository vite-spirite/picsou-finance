//! GoalService.toProgressResponse and the month figures it is built from.

use std::collections::{HashMap, HashSet};

use crate::db::DbHandle;
use chrono::NaiveDate;
use chrono_tz::Tz;
use rust_decimal::Decimal;

use super::dto::{GoalAllocationResponse, GoalProgressResponse, GoalType};
use super::history::{History, MonthActuals};
use super::months::{YearMonth, months_between};
use super::repo::{self, Goal, MonthTable};
use crate::AppState;
use crate::error::{AppError, AppResult};
use crate::ledger::decimal::{HALF_UP, divide};
use crate::ledger::model::{Account, AccountType};
use crate::ledger::prices::PriceRead;
use crate::ledger::{access, holdings, valuation};

/// What every figure is relative to: the prices, today and the zone a creation instant is read in.
pub struct Ctx<'a> {
    pub prices: &'a dyn PriceRead,
    pub today: NaiveDate,
    pub zone: Tz,
}

impl<'a> Ctx<'a> {
    pub fn of(state: &'a AppState) -> Self {
        Self {
            prices: &*state.ledger.prices,
            today: state.clock.today(),
            zone: state.clock.zone(),
        }
    }

    fn current_month(&self) -> YearMonth {
        YearMonth::of(self.today)
    }

    pub fn created_month(&self, goal: &Goal) -> YearMonth {
        YearMonth::of(goal.created_at.with_timezone(&self.zone).date_naive())
    }
}

/// The savings-target figures of a goal.
pub struct Figures {
    pub current_total: Decimal,
    pub percent_complete: Decimal,
    pub months_left: i64,
    pub monthly_needed: Decimal,
    pub avg_monthly_contribution: Option<Decimal>,
    pub is_on_track: Option<bool>,
    pub surplus: Decimal,
}

/// Signed live balances (a LOAN counts against the goal), weighted by the goal owner's share.
async fn current_total(
    conn: &mut DbHandle<'_>,
    ctx: &Ctx<'_>,
    goal: &Goal,
) -> sqlx::Result<Decimal> {
    let shares = access::shares_for(&mut *conn, &goal.accounts, goal.member_id).await?;
    let batch = valuation::ValuationBatch::load(&mut *conn, &goal.accounts).await?;
    valuation::prefetch_batch(ctx.prices, &goal.accounts, &batch, ctx.today).await;
    let mut total = Decimal::ZERO;
    for account in &goal.accounts {
        let live =
            valuation::signed_live_balance_eur(&mut *conn, ctx.prices, account, ctx.today).await?;
        let share = shares.get(&account.id).copied().unwrap_or_default();
        total += access::weigh(live, share);
    }
    Ok(total)
}

fn require_target(goal: &Goal) -> AppResult<(Decimal, NaiveDate)> {
    match (goal.goal_type, goal.target_amount, goal.deadline) {
        (GoalType::SavingsTarget, Some(target), Some(deadline)) => Ok((target, deadline)),
        _ => Err(not_a_savings_target()),
    }
}

/// requireSavingsTarget: the calendar, the backfills and the month amounts need a deadline.
pub fn not_a_savings_target() -> AppError {
    AppError::BadRequest(
        "This operation applies to savings goals, not to a recurring investment plan".to_owned(),
    )
}

pub async fn figures(conn: &mut DbHandle<'_>, ctx: &Ctx<'_>, goal: &Goal) -> AppResult<Figures> {
    let (target, deadline) = require_target(goal)?;
    let current_total = current_total(&mut *conn, ctx, goal).await?;
    let months_left = months_between(ctx.today, deadline).max(0);
    let needed = target - current_total;
    let monthly_needed = if months_left > 0 {
        divide(needed, Decimal::from(months_left), 2, HALF_UP)
    } else {
        needed
    };
    let percent_complete = if target > Decimal::ZERO {
        divide(current_total, target, 4, HALF_UP) * Decimal::ONE_HUNDRED
    } else {
        Decimal::ZERO
    };
    let actuals = MonthActuals::load(&mut *conn, ctx, goal).await?;
    let manuals = repo::month_amounts(&mut *conn, MonthTable::Manual, goal.id).await?;
    let overrides = repo::month_amounts(&mut *conn, MonthTable::Override, goal.id).await?;
    let avg_monthly_contribution = avg_monthly_from_actuals(ctx, &actuals, Some(&manuals));
    let on_track = is_on_track_from_actuals(
        ctx,
        goal,
        monthly_needed,
        &actuals,
        Some(&overrides),
        Some(&manuals),
    );
    let surplus = avg_monthly_contribution.map_or(Decimal::ZERO, |avg| avg - monthly_needed);
    Ok(Figures {
        current_total,
        percent_complete,
        months_left,
        monthly_needed,
        avg_monthly_contribution,
        is_on_track: on_track,
        surplus,
    })
}

/// The month's objective before any override: (target - current) / months left.
pub async fn monthly_needed(
    conn: &mut DbHandle<'_>,
    ctx: &Ctx<'_>,
    goal: &Goal,
) -> AppResult<Decimal> {
    let (target, deadline) = require_target(goal)?;
    let needed = target - current_total(conn, ctx, goal).await?;
    let months_left = months_between(ctx.today, deadline);
    Ok(if months_left > 0 {
        divide(needed, Decimal::from(months_left), 2, HALF_UP)
    } else {
        needed
    })
}

fn avg_monthly_from_actuals(
    ctx: &Ctx<'_>,
    actuals: &MonthActuals<'_>,
    manuals: Option<&HashMap<String, Decimal>>,
) -> Option<Decimal> {
    let end = ctx.current_month().plus_months(-1);
    let mut month = end.plus_months(-2);
    let mut sum = Decimal::ZERO;
    let mut count = 0_i64;
    while month <= end {
        let key = month.to_string();
        if let Some(value) = manuals
            .and_then(|rows| rows.get(&key))
            .copied()
            .or_else(|| {
                let computed = actuals.of(month);
                if computed.incomplete {
                    None
                } else {
                    computed.actual
                }
            })
        {
            sum += value;
            count += 1;
        }
        month = month.plus_months(1);
    }
    if count > 0 {
        return Some(divide(sum, Decimal::from(count), 2, HALF_UP));
    }
    let manuals = manuals.filter(|rows| !rows.is_empty())?;
    let sum: Decimal = manuals.values().sum();
    Some(divide(sum, Decimal::from(manuals.len()), 2, HALF_UP))
}

fn is_on_track_from_actuals(
    ctx: &Ctx<'_>,
    goal: &Goal,
    monthly_needed: Decimal,
    actuals: &MonthActuals<'_>,
    overrides: Option<&HashMap<String, Decimal>>,
    manuals: Option<&HashMap<String, Decimal>>,
) -> Option<bool> {
    if monthly_needed <= Decimal::ZERO {
        return Some(true);
    }
    let mut month = ctx.created_month(goal);
    let end = ctx.current_month();
    if month >= end {
        let current = actuals.of(end);
        let manual = manuals.is_some_and(|rows| rows.contains_key(&end.to_string()));
        return (manual || (!current.incomplete && current.actual.is_some())).then_some(true);
    }
    let mut objective = Decimal::ZERO;
    let mut effective = Decimal::ZERO;
    while month < end {
        let key = month.to_string();
        let actual = actuals.of(month);
        let value = manuals
            .and_then(|rows| rows.get(&key))
            .copied()
            .or_else(|| {
                if actual.incomplete {
                    None
                } else {
                    actual.actual
                }
            })?;
        objective += overrides
            .and_then(|rows| rows.get(&key))
            .copied()
            .unwrap_or(monthly_needed);
        effective += value;
        month = month.plus_months(1);
    }
    Some(effective >= objective)
}

async fn allocation_responses(
    conn: &mut DbHandle<'_>,
    goal: &Goal,
) -> sqlx::Result<Vec<GoalAllocationResponse>> {
    if goal.allocations.is_empty() {
        return Ok(Vec::new());
    }
    let mut names: HashMap<String, Option<String>> = HashMap::new();
    if let Some(account) = goal.accounts.first() {
        for holding in holdings::find_by_account(&mut *conn, account.id).await? {
            names.insert(holding.ticker, holding.name);
        }
    }
    Ok(goal
        .allocations
        .iter()
        .map(|a| GoalAllocationResponse {
            ticker: a.ticker.clone(),
            name: names.get(&a.ticker).cloned().flatten(),
            monthly_amount: a.monthly_amount,
        })
        .collect())
}

/// Preloaded account-level data already fetched by a caller (e.g. `GET /api/dashboard`).
/// Only accounts in `covered_ids` are assumed present in `shares` and `batch`; any goal account
/// outside `covered_ids` (such as a hidden account) is loaded on demand.
pub struct PreloadedContext<'a> {
    pub shares: &'a HashMap<i64, Decimal>,
    pub batch: &'a valuation::ValuationBatch,
    pub covered_ids: &'a HashSet<i64>,
}

/// Batched counterpart of [`to_response`] for all goals of one member (`GET /api/goals` and
/// `GET /api/dashboard`). Replaces per-goal / per-account N+1 queries with a fixed set of batched
/// `ANY($1)` lookups and reuses `preloaded` valuation/share data when supplied.
pub async fn to_responses_batch(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    member_id: i64,
    goals: &[Goal],
    preloaded: Option<PreloadedContext<'_>>,
) -> AppResult<Vec<GoalProgressResponse>> {
    if goals.is_empty() {
        return Ok(Vec::new());
    }
    debug_assert!(goals.iter().all(|g| g.member_id == member_id));

    let responder = state.wealth.savings.account_responses()?;
    let ctx = Ctx::of(state);

    let mut seen_accounts = HashSet::new();
    let mut unique_accounts: Vec<Account> = Vec::new();
    for goal in goals {
        for account in &goal.accounts {
            if seen_accounts.insert(account.id) {
                unique_accounts.push(account.clone());
            }
        }
    }

    let owned_batch;
    let effective_batch: &valuation::ValuationBatch = match preloaded {
        Some(ref p)
            if unique_accounts
                .iter()
                .all(|a| p.covered_ids.contains(&a.id)) =>
        {
            p.batch
        }
        _ => {
            owned_batch = valuation::ValuationBatch::load(&mut *conn, &unique_accounts).await?;
            valuation::prefetch_batch(ctx.prices, &unique_accounts, &owned_batch, ctx.today).await;
            &owned_batch
        }
    };

    let mut shares: HashMap<i64, Decimal> = HashMap::with_capacity(unique_accounts.len());
    let mut missing_share_accounts: Vec<Account> = Vec::new();
    match preloaded {
        Some(ref p) => {
            for account in &unique_accounts {
                if p.covered_ids.contains(&account.id) {
                    if let Some(s) = p.shares.get(&account.id) {
                        shares.insert(account.id, *s);
                    }
                } else {
                    missing_share_accounts.push(account.clone());
                }
            }
        }
        None => {
            missing_share_accounts.clone_from(&unique_accounts);
        }
    }
    if !missing_share_accounts.is_empty() {
        let fetched = access::shares_for(&mut *conn, &missing_share_accounts, member_id).await?;
        shares.extend(fetched);
    }

    let mut raw_responses = responder
        .to_responses_on(state, &mut *conn, &unique_accounts, Some(effective_batch))
        .await?;

    let mut account_responses: HashMap<i64, serde_json::Value> =
        HashMap::with_capacity(unique_accounts.len());
    let mut signed_live: HashMap<i64, Decimal> = HashMap::with_capacity(unique_accounts.len());
    for account in &unique_accounts {
        let live = match raw_responses.remove(&account.id) {
            Some((json, Some(balance_eur))) => {
                account_responses.insert(account.id, json);
                balance_eur
            }
            Some((json, None)) => {
                account_responses.insert(account.id, json);
                valuation::valuation_from_batch(ctx.prices, account, effective_batch, ctx.today)
                    .await
                    .live_eur
            }
            None => {
                valuation::valuation_from_batch(ctx.prices, account, effective_batch, ctx.today)
                    .await
                    .live_eur
            }
        };
        let signed = if account.account_type == AccountType::Loan {
            -live
        } else {
            live
        };
        signed_live.insert(account.id, signed);
    }

    let savings_goal_ids: Vec<i64> = goals
        .iter()
        .filter(|g| g.goal_type == GoalType::SavingsTarget)
        .map(|g| g.id)
        .collect();
    let mut savings_account_ids = Vec::new();
    let mut seen_savings_accounts = HashSet::new();
    for goal in goals
        .iter()
        .filter(|g| g.goal_type == GoalType::SavingsTarget)
    {
        for account in &goal.accounts {
            if seen_savings_accounts.insert(account.id) {
                savings_account_ids.push(account.id);
            }
        }
    }

    let manuals_by_goal =
        repo::month_amounts_for_goals(&mut *conn, MonthTable::Manual, &savings_goal_ids).await?;
    let overrides_by_goal =
        repo::month_amounts_for_goals(&mut *conn, MonthTable::Override, &savings_goal_ids).await?;

    let history = History::load(&mut *conn, &ctx, member_id, &savings_account_ids).await?;

    let mut out = Vec::with_capacity(goals.len());
    for goal in goals {
        let mut accounts = Vec::with_capacity(goal.accounts.len());
        for account in &goal.accounts {
            let value = match account_responses.get(&account.id) {
                Some(v) => v.clone(),
                None => responder.to_response_on(state, &mut *conn, account).await?,
            };
            accounts.push(value);
        }

        let mut current_total = Decimal::ZERO;
        for account in &goal.accounts {
            let live = signed_live.get(&account.id).copied().unwrap_or_default();
            let share = shares.get(&account.id).copied().unwrap_or_default();
            current_total += access::weigh(live, share);
        }

        let mut response = GoalProgressResponse {
            id: goal.id,
            name: goal.name.clone(),
            goal_type: goal.goal_type,
            target_amount: None,
            deadline: None,
            created_at: goal.created_at,
            history_start_month: goal.history_start_month.clone(),
            accounts,
            current_total,
            percent_complete: None,
            months_left: 0,
            monthly_needed: None,
            avg_monthly_contribution: None,
            is_on_track: Some(true),
            surplus: None,
            monthly_amount: goal.monthly_amount,
            expected_return: goal.expected_return,
            start_date: goal.start_date,
            end_date: goal.end_date,
            allocations: Vec::new(),
        };

        match goal.goal_type {
            GoalType::RecurringInvestment => {
                if !goal.allocations.is_empty() {
                    let mut names: HashMap<&str, Option<&str>> = HashMap::new();
                    if let Some(account) = goal.accounts.first()
                        && let Some(lines) = effective_batch.holdings.get(&account.id)
                    {
                        for holding in lines {
                            names.insert(holding.ticker.as_str(), holding.name.as_deref());
                        }
                    }
                    response.allocations = goal
                        .allocations
                        .iter()
                        .map(|a| GoalAllocationResponse {
                            ticker: a.ticker.clone(),
                            name: names
                                .get(a.ticker.as_str())
                                .copied()
                                .flatten()
                                .map(str::to_owned),
                            monthly_amount: a.monthly_amount,
                        })
                        .collect();
                }
            }
            GoalType::SavingsTarget => {
                let (target, deadline) = require_target(goal)?;
                let months_left = months_between(ctx.today, deadline).max(0);
                let needed = target - current_total;
                let monthly_needed = if months_left > 0 {
                    divide(needed, Decimal::from(months_left), 2, HALF_UP)
                } else {
                    needed
                };
                let percent_complete = if target > Decimal::ZERO {
                    divide(current_total, target, 4, HALF_UP) * Decimal::ONE_HUNDRED
                } else {
                    Decimal::ZERO
                };
                let manuals = manuals_by_goal.get(&goal.id);
                let overrides = overrides_by_goal.get(&goal.id);
                let month_actuals =
                    MonthActuals::from_history(&ctx, goal, &shares, history.clone());
                let avg = avg_monthly_from_actuals(&ctx, &month_actuals, manuals);
                let on_track = is_on_track_from_actuals(
                    &ctx,
                    goal,
                    monthly_needed,
                    &month_actuals,
                    overrides,
                    manuals,
                );
                let surplus = avg.map_or(Decimal::ZERO, |a| a - monthly_needed);
                response.target_amount = goal.target_amount;
                response.deadline = goal.deadline;
                response.percent_complete = Some(percent_complete);
                response.months_left = months_left;
                response.monthly_needed = Some(monthly_needed);
                response.avg_monthly_contribution = avg;
                response.is_on_track = on_track;
                response.surplus = Some(surplus);
            }
        }
        out.push(response);
    }
    Ok(out)
}

/// GoalService.toProgressResponse: branches on the type, since a recurring plan has no target.
pub async fn to_response(
    state: &AppState,
    conn: &mut DbHandle<'_>,
    goal: &Goal,
) -> AppResult<GoalProgressResponse> {
    let responder = state.wealth.savings.account_responses()?;
    // Every price at once: read account by account, slow ones would add up.
    let batch = valuation::ValuationBatch::load(&mut *conn, &goal.accounts).await?;
    let today = state.clock.today();
    valuation::prefetch_batch(&*state.ledger.prices, &goal.accounts, &batch, today).await;
    let mut accounts = Vec::with_capacity(goal.accounts.len());
    for account in &goal.accounts {
        accounts.push(responder.to_response_on(state, &mut *conn, account).await?);
    }
    let ctx = Ctx::of(state);
    let mut response = GoalProgressResponse {
        id: goal.id,
        name: goal.name.clone(),
        goal_type: goal.goal_type,
        target_amount: None,
        deadline: None,
        created_at: goal.created_at,
        history_start_month: goal.history_start_month.clone(),
        accounts,
        current_total: Decimal::ZERO,
        percent_complete: None,
        months_left: 0,
        monthly_needed: None,
        avg_monthly_contribution: None,
        is_on_track: Some(true),
        surplus: None,
        monthly_amount: goal.monthly_amount,
        expected_return: goal.expected_return,
        start_date: goal.start_date,
        end_date: goal.end_date,
        allocations: Vec::new(),
    };
    match goal.goal_type {
        GoalType::RecurringInvestment => {
            response.current_total = current_total(&mut *conn, &ctx, goal).await?;
            response.allocations = allocation_responses(&mut *conn, goal).await?;
        }
        GoalType::SavingsTarget => {
            let f = figures(&mut *conn, &ctx, goal).await?;
            response.target_amount = goal.target_amount;
            response.deadline = goal.deadline;
            response.current_total = f.current_total;
            response.percent_complete = Some(f.percent_complete);
            response.months_left = f.months_left;
            response.monthly_needed = Some(f.monthly_needed);
            response.avg_monthly_contribution = f.avg_monthly_contribution;
            response.is_on_track = f.is_on_track;
            response.surplus = Some(f.surplus);
        }
    }
    Ok(response)
}
