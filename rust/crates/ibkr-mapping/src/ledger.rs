//! The account's ledger from the broker's account-summary rows: for each account its base currency
//! and, for each currency, the cash balance and the exchange rate to the base currency. Pure.
//!
//! A ledger that cannot be built never fails the totals: [`ledgers`] returns what it could build
//! and a reason for the rest. The reason names tags, currency codes and a count of accounts, never
//! an account or an amount.

use std::collections::{BTreeMap, BTreeSet};

use connector_wire::execution::{AccountLedger, AccountValue, CurrencyLedger};
use rust_decimal::Decimal;

use crate::records::AccountRow;

/// The prefix the broker puts before a tag when its per-currency prefix setting is on.
const PREFIX: &str = "$LEDGER-";
const CASH: &str = "CashBalance";
const RATE: &str = "ExchangeRate";
/// The currency of a row that totals the account in its base currency.
const BASE: &str = "BASE";

/// What [`ledgers`] built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ledgers {
    /// The accounts whose ledger is complete.
    pub ledger: Vec<AccountLedger>,
    /// Why a ledger is missing or short; `None` when every account the totals name has one.
    pub unavailable: Option<String>,
}

#[derive(Default)]
struct Currency {
    cash: Vec<String>,
    rate: Vec<String>,
}

/// The ledger of each account the `totals` name, from `rows`.
///
/// Rows keyed by an account the totals name belong to it. Rows keyed by `group`, the account
/// group the request named, are the ledger of the one account when the totals name exactly one
/// account, and of no account when they name several, because the group's values are summed over
/// its accounts. The base currency is the one code the account's totals are stated in.
///
/// `totals` must be all the totals of the request the rows came from. With filtered totals the
/// group's summed rows would be given to one account without a reason.
///
/// A balance is passed on exactly as the broker states it, finer than its currency's unit or not.
#[must_use]
pub fn ledgers(group: &str, rows: &[AccountRow], totals: &[AccountValue]) -> Ledgers {
    let accounts: BTreeSet<&str> = totals.iter().map(|total| total.account.as_str()).collect();
    let mut problems = BTreeSet::new();
    if accounts.is_empty() {
        problems.insert("the totals name no account".to_owned());
    }
    let single = accounts.len() == 1;
    let mut ledger = Vec::new();
    for &account in &accounts {
        let own = by_currency(rows.iter().filter(|row| row.account == account));
        let own = if own.is_empty() && single && group != account {
            by_currency(rows.iter().filter(|row| row.account == group))
        } else {
            own
        };
        if own.is_empty() {
            problems.insert(if single {
                "no CashBalance rows for the account".to_owned()
            } else {
                format!(
                    "no CashBalance rows keyed by an account, and the group's rows are summed over {} accounts",
                    accounts.len()
                )
            });
            continue;
        }
        match build(account, totals, &own) {
            Ok(built) => ledger.push(built),
            Err(found) => problems.extend(found),
        }
    }
    let unavailable = (!problems.is_empty()).then(|| reason(problems));
    Ledgers { ledger, unavailable }
}

/// The `CashBalance` and `ExchangeRate` values of `rows` by currency, leaving out `BASE`.
fn by_currency<'a>(rows: impl Iterator<Item = &'a AccountRow>) -> BTreeMap<&'a str, Currency> {
    let mut currencies: BTreeMap<&str, Currency> = BTreeMap::new();
    for row in rows.filter(|row| row.currency != BASE) {
        let tag = row.tag.strip_prefix(PREFIX).unwrap_or(&row.tag);
        let entry = currencies.entry(row.currency.as_str()).or_default();
        match tag {
            CASH => entry.cash.push(row.value.clone()),
            RATE => entry.rate.push(row.value.clone()),
            _ => {}
        }
    }
    currencies.retain(|_, c| !c.cash.is_empty() || !c.rate.is_empty());
    currencies
}

fn build(
    account: &str,
    totals: &[AccountValue],
    currencies: &BTreeMap<&str, Currency>,
) -> Result<AccountLedger, Vec<String>> {
    let mut problems = Vec::new();
    let stated: BTreeSet<&str> = totals
        .iter()
        .filter(|total| total.account == account && total.currency != BASE)
        .map(|total| total.currency.as_str())
        .collect();
    let base = match stated.iter().collect::<Vec<_>>().as_slice() {
        [one] => Some((**one).to_owned()),
        _ => {
            problems.push("the totals of an account are not stated in exactly one currency".to_owned());
            None
        }
    };
    let mut built = Vec::new();
    for (&code, found) in currencies {
        let shown = shown(code);
        match (found.cash.as_slice(), found.rate.as_slice()) {
            ([cash], [rate]) => {
                // Exact and as the broker states it: a ledger holds balances finer than the unit.
                let cash = Decimal::from_str_exact(cash)
                    .map_err(|_| format!("{CASH} of currency {shown} is not an amount"));
                let rate = Decimal::from_str_exact(rate)
                    .ok()
                    .filter(|rate| *rate > Decimal::ZERO)
                    .ok_or_else(|| format!("{RATE} of currency {shown} is not a positive number"));
                match (cash, rate) {
                    (Ok(cash), Ok(exchange_rate)) => built.push(CurrencyLedger {
                        currency: code.to_owned(),
                        cash,
                        exchange_rate,
                    }),
                    (cash, rate) => problems.extend([cash.err(), rate.err()].into_iter().flatten()),
                }
            }
            (cash, rate) => {
                for (tag, n) in [(CASH, cash.len()), (RATE, rate.len())] {
                    match n {
                        0 => problems.push(format!("{tag} is missing for currency {shown}")),
                        1 => {}
                        _ => problems.push(format!("{tag} is repeated for currency {shown}")),
                    }
                }
            }
        }
    }
    match base {
        Some(base) if problems.is_empty() => Ok(AccountLedger {
            account: account.to_owned(),
            base_currency: base,
            currencies: built,
        }),
        _ => Err(problems),
    }
}

/// A currency code as the reason may print it: only one of the shape a code has.
fn shown(code: &str) -> String {
    let plain = !code.is_empty() && code.len() <= 8 && code.bytes().all(|b| b.is_ascii_uppercase());
    if plain {
        code.to_owned()
    } else {
        "of an unusual code".to_owned()
    }
}

/// The problems as one text. A text with a run of three or more digits is not printed.
fn reason(problems: BTreeSet<String>) -> String {
    let text = problems.into_iter().collect::<Vec<_>>().join("; ");
    let digits = text
        .as_bytes()
        .windows(3)
        .any(|w| w.iter().all(u8::is_ascii_digit));
    if digits {
        return "the ledger could not be built".to_owned();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(account: &str, tag: &str, value: &str, currency: &str) -> AccountRow {
        AccountRow {
            account: account.to_owned(),
            tag: tag.to_owned(),
            value: value.to_owned(),
            currency: currency.to_owned(),
        }
    }

    fn total(account: &str, currency: &str) -> AccountValue {
        AccountValue {
            account: account.to_owned(),
            tag: "NetLiquidation".to_owned(),
            amount: Decimal::ONE,
            currency: currency.to_owned(),
        }
    }

    fn cash_rows(account: &str, prefix: &str) -> Vec<AccountRow> {
        vec![
            row(account, &format!("{prefix}CashBalance"), "100.5", "USD"),
            row(account, &format!("{prefix}ExchangeRate"), "1", "USD"),
            row(account, &format!("{prefix}CashBalance"), "9000", "JPY"),
            row(account, &format!("{prefix}ExchangeRate"), "0.0067", "JPY"),
            row(account, &format!("{prefix}CashBalance"), "999", "BASE"),
        ]
    }

    #[test]
    fn prefixed_and_bare_tags_give_the_same_ledger() {
        let totals = [total("ACC-1", "USD")];
        let bare = ledgers("All", &cash_rows("ACC-1", ""), &totals);
        let prefixed = ledgers("All", &cash_rows("ACC-1", PREFIX), &totals);
        assert_eq!(bare, prefixed);
        assert_eq!(bare.unavailable, None);
        let account = &bare.ledger[0];
        assert_eq!(account.base_currency, "USD");
        let codes: Vec<_> = account.currencies.iter().map(|c| c.currency.as_str()).collect();
        assert_eq!(codes, ["JPY", "USD"], "BASE is left out");
        assert_eq!(account.currencies[1].cash.to_string(), "100.5");
    }

    #[test]
    fn the_groups_rows_are_the_ledger_of_the_one_account_the_totals_name() {
        let got = ledgers("All", &cash_rows("All", ""), &[total("ACC-1", "USD")]);
        assert_eq!(got.unavailable, None);
        assert_eq!(got.ledger[0].account, "ACC-1");
    }

    #[test]
    fn the_groups_rows_are_the_ledger_of_no_account_when_the_totals_name_several() {
        let totals = [total("ACC-1", "USD"), total("ACC-2", "USD")];
        let got = ledgers("All", &cash_rows("All", ""), &totals);
        assert!(got.ledger.is_empty());
        let reason = got.unavailable.unwrap();
        assert!(reason.contains("2 accounts"), "{reason}");
    }

    #[test]
    fn an_account_with_its_own_rows_has_a_ledger_beside_one_without() {
        let totals = [total("ACC-1", "USD"), total("ACC-2", "EUR")];
        let got = ledgers("All", &cash_rows("ACC-1", ""), &totals);
        assert_eq!(got.ledger.len(), 1);
        assert!(got.unavailable.is_some());
    }

    #[test]
    fn a_missing_rate_is_a_reason_that_names_the_tag_and_the_currency() {
        let mut rows = cash_rows("ACC-1", "");
        rows.remove(3);
        let got = ledgers("All", &rows, &[total("ACC-1", "USD")]);
        assert!(got.ledger.is_empty());
        assert_eq!(
            got.unavailable.unwrap(),
            "ExchangeRate is missing for currency JPY"
        );
    }

    #[test]
    fn a_balance_is_kept_exactly_whatever_its_scale() {
        let mut rows = cash_rows("ACC-1", "");
        rows[0].value = "100.505".to_owned();
        rows[2].value = "0.5".to_owned();
        let got = ledgers("All", &rows, &[total("ACC-1", "USD")]);
        assert_eq!(got.unavailable, None);
        let cash: Vec<_> = got.ledger[0]
            .currencies
            .iter()
            .map(|c| c.cash.to_string())
            .collect();
        assert_eq!(cash, ["0.5", "100.505"], "JPY has no places, USD two");
    }

    #[test]
    fn totals_in_two_currencies_have_no_base() {
        let totals = [total("ACC-1", "USD"), total("ACC-1", "EUR")];
        let got = ledgers("All", &cash_rows("ACC-1", ""), &totals);
        assert!(got.ledger.is_empty());
        assert!(got.unavailable.is_some());
    }

    #[test]
    fn totals_in_one_code_and_in_base_give_that_code() {
        let totals = [total("ACC-1", "USD"), total("ACC-1", "BASE")];
        let got = ledgers("All", &cash_rows("ACC-1", ""), &totals);
        assert_eq!(got.unavailable, None);
        assert_eq!(got.ledger[0].base_currency, "USD");
    }

    #[test]
    fn totals_only_in_base_give_no_base_and_a_reason() {
        let got = ledgers("All", &cash_rows("ACC-1", ""), &[total("ACC-1", "BASE")]);
        assert!(got.ledger.is_empty());
        assert!(got.unavailable.unwrap().contains("exactly one currency"));
    }

    #[test]
    fn no_totals_and_no_rows_give_a_reason() {
        let got = ledgers("All", &[], &[]);
        assert!(got.ledger.is_empty());
        assert!(got.unavailable.is_some());
    }

    #[test]
    fn a_reason_with_a_run_of_digits_is_not_printed() {
        let problems = BTreeSet::from(["x 123 y".to_owned()]);
        assert_eq!(reason(problems), "the ledger could not be built");
    }
}
