//! Shared snapshot and paired-transfer history for goal summaries and calendars.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;

use super::dto::ContributionSource;
use super::months::YearMonth;
use super::progress::Ctx;
use super::repo::Goal;
use crate::db::DbHandle;
use crate::ledger::decimal::{HALF_UP, set_scale};
use crate::ledger::model::{Account, AccountType, AssetClass, Transaction, TransactionType};
use crate::ledger::{access, accounts, providers, transactions, transfers};

struct Leg {
    account_id: i64,
    date: NaiveDate,
    eur: Decimal,
}

pub(super) struct History {
    balances: HashMap<i64, Vec<(NaiveDate, Decimal)>>,
    pairs: Vec<[Leg; 2]>,
    unmatched: HashSet<(i64, YearMonth)>,
    other_cash: HashSet<(i64, YearMonth)>,
}

impl History {
    pub(super) async fn load(
        conn: &mut DbHandle<'_>,
        ctx: &Ctx<'_>,
        member_id: i64,
        account_ids: &[i64],
    ) -> sqlx::Result<Arc<Self>> {
        let mut history = Self {
            balances: HashMap::new(),
            pairs: Vec::new(),
            unmatched: HashSet::new(),
            other_cash: HashSet::new(),
        };
        if account_ids.is_empty() {
            return Ok(Arc::new(history));
        }

        let rows: Vec<(i64, NaiveDate, Decimal)> = crate::db::query_as(
            "SELECT account_id, date, balance FROM balance_snapshot \
             WHERE account_id = ANY($1) AND date <= $2 AND carried_back = FALSE \
             ORDER BY account_id, date",
        )
        .bind(account_ids)
        .bind(ctx.today)
        .fetch_all(&mut *conn)
        .await?;
        for (id, date, balance) in rows {
            history
                .balances
                .entry(id)
                .or_default()
                .push((date, balance));
        }

        // A counterpart can be outside every goal. Include hidden owned accounts, which may
        // still hold transfers recognized before the member hid them.
        let owned_ids: Vec<_> = accounts::find_all_by_member(&mut *conn, member_id)
            .await?
            .into_iter()
            .filter(|account| {
                !matches!(
                    account.account_type,
                    AccountType::Loan | AccountType::PeerLoan
                )
            })
            .map(|account| account.id)
            .collect();
        let category_ids: HashSet<i64> = crate::db::query_scalar(
            "SELECT id FROM category WHERE member_id = $1 AND kind = 'TRANSFER'::category_kind",
        )
        .bind(member_id)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        let is_recognized =
            |tx: &Transaction| tx.category_id.is_some_and(|id| category_ids.contains(&id));
        let rows: Vec<_> = transactions::find_by_accounts_between(
            &mut *conn,
            &owned_ids,
            NaiveDate::from_ymd_opt(1, 1, 1).expect("valid calendar start"),
            ctx.today,
        )
        .await?
        .into_iter()
        .filter(transfers::is_candidate)
        .collect();
        let mut matched = HashSet::new();
        let mut rates = HashMap::new();
        let wanted: HashSet<_> = account_ids.iter().copied().collect();
        for (debit, credit) in transfers::unique_pairs(&rows, &category_ids) {
            let [debit_row, credit_row] = [&rows[debit], &rows[credit]];
            if !is_recognized(debit_row) || !is_recognized(credit_row) {
                continue;
            }
            if !wanted.contains(&debit_row.account_id) && !wanted.contains(&credit_row.account_id) {
                continue;
            }
            let currency = debit_row.native_currency.to_ascii_uppercase();
            let rate = if currency == "EUR" {
                Some(Decimal::ONE)
            } else if let Some(rate) = rates.get(&currency) {
                *rate
            } else {
                let rate = ctx.prices.fx_rate_eur(&currency).await;
                rates.insert(currency, rate);
                rate
            };
            if let Some(rate) = rate {
                history.pairs.push([debit_row, credit_row].map(|row| Leg {
                    account_id: row.account_id,
                    date: row.date,
                    eur: row.amount * rate,
                }));
                matched.extend([debit, credit]);
            }
        }
        for (index, tx) in rows.iter().enumerate() {
            let provider_marks_transfer = tx.category.as_deref().is_some_and(|category| {
                matches!(
                    category.to_ascii_uppercase().as_str(),
                    "TRANSFER" | "TRANSFER_IN" | "TRANSFER_OUT"
                )
            });
            if !wanted.contains(&tx.account_id) || matched.contains(&index) {
                continue;
            }
            let key = (tx.account_id, YearMonth::of(tx.date));
            if is_recognized(tx) || provider_marks_transfer {
                history.unmatched.insert(key);
            } else if matches!(
                tx.tx_type,
                None | Some(TransactionType::Deposit | TransactionType::Withdrawal)
            ) {
                // Ordinary cash activity could explain the change in balance.
                history.other_cash.insert(key);
            }
        }
        Ok(Arc::new(history))
    }

    fn balance_on_or_before(
        &self,
        account_id: i64,
        date: NaiveDate,
    ) -> Option<(NaiveDate, Decimal)> {
        let rows = self.balances.get(&account_id)?;
        let end = rows.partition_point(|(date_in_history, _)| *date_in_history <= date);
        end.checked_sub(1).map(|index| rows[index])
    }
}

// The provider harvest windows and the ledger pairing lookback happen to have the same length.
// Coverage is anchored to the last successful account sync, not the pairing run or today's date.
fn uses_bounded_ledger(account: &Account) -> bool {
    if account.is_manual || !account.currency.eq_ignore_ascii_case("EUR") {
        return false;
    }
    let id = account.external_account_id.as_deref();
    let cash_account = matches!(
        AssetClass::of(account.account_type),
        AssetClass::Current | AssetClass::Savings
    );
    cash_account
        && (providers::has_complete_ledger_id(id)
            || id.is_some_and(|id| {
                providers::COMPLETE_LEDGER_PREFIXES
                    .iter()
                    .any(|prefix| id.starts_with(prefix))
            }))
}

#[derive(Default)]
struct Flows {
    booked: Decimal,
    last_booked: Option<NaiveDate>,
    contribution: Decimal,
}

#[derive(Default)]
pub(super) struct Month {
    pub(super) actual: Option<Decimal>,
    pub(super) returns: Option<Decimal>,
    pub(super) source: Option<ContributionSource>,
    pub(super) incomplete: bool,
}

pub(super) struct MonthActuals<'g> {
    goal: &'g Goal,
    today: NaiveDate,
    zone: chrono_tz::Tz,
    shares: HashMap<i64, Decimal>,
    history: Arc<History>,
    flows: HashMap<(i64, YearMonth), Flows>,
}

impl<'g> MonthActuals<'g> {
    pub(super) async fn load(
        conn: &mut DbHandle<'_>,
        ctx: &Ctx<'_>,
        goal: &'g Goal,
    ) -> sqlx::Result<Self> {
        let shares = access::shares_for(&mut *conn, &goal.accounts, goal.member_id).await?;
        let ids: Vec<_> = goal.accounts.iter().map(|account| account.id).collect();
        let history = History::load(conn, ctx, goal.member_id, &ids).await?;
        Ok(Self::from_history(ctx, goal, &shares, history))
    }

    pub(super) fn from_history(
        ctx: &Ctx<'_>,
        goal: &'g Goal,
        shares: &HashMap<i64, Decimal>,
        history: Arc<History>,
    ) -> Self {
        let shares: HashMap<_, _> = goal
            .accounts
            .iter()
            .filter_map(|account| shares.get(&account.id).map(|share| (account.id, *share)))
            .filter(|(_, share)| !share.is_zero())
            .collect();
        let mut flows: HashMap<_, Flows> = HashMap::new();
        for [debit, credit] in &history.pairs {
            let both_linked =
                shares.contains_key(&debit.account_id) && shares.contains_key(&credit.account_id);
            for leg in [debit, credit] {
                let Some(share) = shares.get(&leg.account_id) else {
                    continue;
                };
                let booked_month = YearMonth::of(leg.date);
                let contribution_month = if both_linked {
                    YearMonth::of(credit.date)
                } else {
                    booked_month
                };
                let amount = access::weigh(leg.eur, *share);
                let booked = flows.entry((leg.account_id, booked_month)).or_default();
                booked.booked += amount;
                booked.last_booked = booked.last_booked.max(Some(leg.date));
                flows
                    .entry((leg.account_id, contribution_month))
                    .or_default()
                    .contribution += amount;
            }
        }
        Self {
            goal,
            today: ctx.today,
            zone: ctx.zone,
            shares,
            history,
            flows,
        }
    }

    pub(super) fn first_transfer_month(&self) -> Option<YearMonth> {
        self.flows
            .keys()
            .chain(
                self.history
                    .unmatched
                    .iter()
                    .filter(|(id, _)| self.shares.contains_key(id)),
            )
            .map(|(_, month)| *month)
            .min()
    }

    pub(super) fn of(&self, ym: YearMonth) -> Month {
        if ym > YearMonth::of(self.today) {
            return Month::default();
        }
        let previous_end = ym.plus_months(-1).at_end_of_month();
        let start = previous_end.succ_opt().expect("valid month");
        let end = ym.at_end_of_month().min(self.today);
        let mut month = Month::default();
        let mut actual = Decimal::ZERO;
        let mut returns = Decimal::ZERO;
        let mut has_returns = true;
        let mut missing_amount = false;
        let mut use_transfers = false;
        let mut use_snapshots = false;

        for account in &self.goal.accounts {
            let Some(share) = self.shares.get(&account.id) else {
                continue;
            };
            let key = (account.id, ym);
            let flows = self.flows.get(&key);
            let bounded_ledger = uses_bounded_ledger(account);
            let covered = bounded_ledger
                && account.last_synced_at.is_some_and(|time| {
                    let through = time.with_timezone(&self.zone).date_naive();
                    let since = through.checked_sub_days(Days::new(90));
                    through >= end && since.is_some_and(|since| since <= start)
                });
            if self.history.unmatched.contains(&key)
                || (bounded_ledger && !covered && flows.is_none())
            {
                use_transfers = true;
                month.incomplete = true;
                missing_amount = true;
                has_returns = false;
                continue;
            }

            let start_balance = self.history.balance_on_or_before(account.id, previous_end);
            let end_balance = self.history.balance_on_or_before(account.id, end);
            let delta = start_balance
                .zip(end_balance)
                .map(|((_, before), (_, after))| {
                    let difference = if account.account_type == AccountType::Loan {
                        before - after
                    } else {
                        after - before
                    };
                    access::weigh(difference, *share)
                });
            if flows.is_some() || covered {
                use_transfers = true;
                actual += flows.map_or(Decimal::ZERO, |flows| flows.contribution);
                month.incomplete |= bounded_ledger && !covered;
                let fresh_closes =
                    start_balance
                        .zip(end_balance)
                        .is_some_and(|((start, _), (close, _))| {
                            YearMonth::of(start) == ym.plus_months(-1)
                                && YearMonth::of(close) == ym
                                && flows
                                    .and_then(|flows| flows.last_booked)
                                    .is_none_or(|date| date <= close)
                        });
                if let Some(delta) = delta.filter(|_| {
                    fresh_closes
                        && (!bounded_ledger || covered)
                        && !self.history.other_cash.contains(&key)
                }) {
                    returns += delta - flows.map_or(Decimal::ZERO, |flows| flows.booked);
                } else {
                    has_returns = false;
                }
            } else if let Some(delta) = delta {
                use_snapshots = true;
                actual += delta;
                has_returns = false;
            } else {
                month.incomplete = true;
                missing_amount = true;
                has_returns = false;
            }
        }

        month.source = match (use_transfers, use_snapshots) {
            (true, true) => Some(ContributionSource::Mixed),
            (true, false) => Some(ContributionSource::Transfers),
            (false, true) => Some(ContributionSource::Snapshots),
            (false, false) => None,
        };
        month.incomplete |= month.source.is_none();
        month.actual =
            (month.source.is_some() && !missing_amount).then(|| set_scale(actual, 2, HALF_UP));
        month.returns = (use_transfers && has_returns).then(|| set_scale(returns, 2, HALF_UP));
        month
    }
}
