use picsou::ledger::{
    accounts::NewAccount,
    model::{AccountType, NewTransaction},
    snapshots, transactions, transfers,
};
use serde_json::{Value, json};

use super::{
    goals::Fixture,
    support::{account, d, day},
};

async fn create_goal(f: &Fixture, account_ids: &[i64]) -> i64 {
    let response = f
        .admin
        .post("/api/goals")
        .json(&json!({
            "name": "Example goal", "type": "SAVINGS_TARGET", "targetAmount": 1000,
            "deadline": "2027-01-31", "accountIds": account_ids,
        }))
        .send()
        .await;
    assert_eq!(response.status, 201, "{}", response.text());
    response.json()["id"].as_i64().unwrap()
}

async fn monthly_entries(f: &Fixture, id: i64) -> Value {
    let response = f.admin.get(&format!("/api/goals/{id}/months")).send().await;
    assert_eq!(response.status, 200, "{}", response.text());
    response.json()
}

async fn connected_account(f: &Fixture, external_id: &str) -> i64 {
    let mut draft = NewAccount::new(f.member, "Example account", AccountType::Savings);
    draft.is_manual = false;
    draft.external_account_id = Some(external_id.to_owned());
    draft.last_synced_at = Some(f.app.state.clock.now());
    account(&f.app, draft).await.id
}

fn entry<'a>(entries: &'a Value, month: &str) -> &'a Value {
    entries
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["yearMonth"] == month)
        .unwrap_or_else(|| panic!("missing month {month}: {entries}"))
}

#[tokio::test]
async fn cross_month_internal_transfers_cancel_and_snapshot_fallback_is_per_account() {
    let f = Fixture::new().await;
    let now = f.app.state.clock.now();
    let debit = connected_account(&f, "bourso_example_debit").await;
    let credit = connected_account(&f, "bourso_example_credit").await;
    let outside = f.account(f.member, AccountType::Checking, "0").await;
    let manual = f.account(f.member, AccountType::Savings, "40").await;

    for (account_id, date, amount) in [
        (debit, "2025-11-30", "-100"),
        (credit, "2025-12-01", "100"),
        (outside, "2025-12-10", "-100"),
        (credit, "2025-12-10", "100"),
        (credit, "2026-01-10", "-30"),
        (outside, "2026-01-10", "30"),
    ] {
        let tx = NewTransaction::new(account_id, day(date), "Example transfer", d(amount));
        transactions::insert(&f.app.state.db, &tx, now)
            .await
            .unwrap();
    }
    let paired = transfers::pair_all(&f.app.state.db, f.member, f.app.state.clock.today(), now)
        .await
        .unwrap();
    assert_eq!(paired, 6);
    let mut conn = f.app.state.db.pool_handle();
    for (date, balances) in [
        ("2025-10-31", ["200", "0", "0"]),
        ("2025-11-30", ["100", "0", "20"]),
        ("2025-12-31", ["100", "200", "40"]),
        ("2026-01-15", ["100", "170", "40"]),
    ] {
        for (account_id, value) in [debit, credit, manual].into_iter().zip(balances) {
            snapshots::upsert(&mut conn, account_id, d(value), d("0"), day(date), now)
                .await
                .unwrap();
        }
    }

    let transfers_only = monthly_entries(&f, create_goal(&f, &[debit, credit]).await).await;
    let november = entry(&transfers_only, "2025-11");
    let december = entry(&transfers_only, "2025-12");
    assert_eq!(d(&november["actual"].to_string()), d("0"));
    assert_eq!(d(&december["actual"].to_string()), d("100"));
    assert_eq!(d(&november["returns"].to_string()), d("0"));
    assert_eq!(d(&december["returns"].to_string()), d("0"));
    let january = entry(&transfers_only, "2026-01");
    assert_eq!(d(&january["actual"].to_string()), d("-30"));
    assert_eq!(d(&january["returns"].to_string()), d("0"));

    let mixed = monthly_entries(&f, create_goal(&f, &[debit, credit, manual]).await).await;
    let december = entry(&mixed, "2025-12");
    assert_eq!(december["source"], "MIXED");
    assert_eq!(d(&december["actual"].to_string()), d("120"));
}

#[tokio::test]
async fn incomplete_transfer_history_differs_from_a_known_empty_month() {
    let f = Fixture::new().await;
    let now = f.app.state.clock.now();
    let savings = connected_account(&f, "bourso_example_savings").await;
    let mut tx = NewTransaction::new(savings, day("2025-11-15"), "Example transfer", d("100"));
    tx.category = Some("TRANSFER_IN".to_owned());
    transactions::insert(&f.app.state.db, &tx, now)
        .await
        .unwrap();
    let mut conn = f.app.state.db.pool_handle();
    for (date, amount) in [
        ("2025-06-30", "0"),
        ("2025-07-31", "50"),
        ("2025-10-31", "50"),
        ("2025-11-30", "150"),
        ("2025-12-31", "150"),
    ] {
        snapshots::upsert(&mut conn, savings, d(amount), d("0"), day(date), now)
            .await
            .unwrap();
    }

    let id = create_goal(&f, &[savings]).await;
    let response = f
        .admin
        .post(&format!("/api/goals/{id}/history/extend"))
        .send()
        .await;
    assert_eq!(response.status, 200, "{}", response.text());
    let months = monthly_entries(&f, id).await;
    for month in ["2025-07", "2025-11"] {
        let incomplete = entry(&months, month);
        assert_eq!(incomplete["incomplete"], true);
        assert!(incomplete["actual"].is_null());
        assert!(incomplete["returns"].is_null());
    }
    let covered = entry(&months, "2025-12");
    assert_eq!(covered["incomplete"], false);
    assert_eq!(covered["source"], "TRANSFERS");
    assert_eq!(d(&covered["actual"].to_string()), d("0"));
}
