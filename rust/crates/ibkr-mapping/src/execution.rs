//! From the broker's execution records to the execution interface's types. Pure: no I/O. Numbers
//! are read as decimals ([`crate::number`]); account amounts and commissions are money at their
//! currency's scale and are refused when that would round them.

use connector_wire::execution::{AccountValue, Execution, Order, Position, Side};

use crate::Refusal;
use crate::number::{decimal_of, optional, settled};
use crate::records::{
    AccountRow, Action, CommissionRecord, ExecutionRecord, FillSide, OrderRecord, OrderStatusRecord,
    PositionRecord,
};

/// The account summary tags the interface reports.
pub const ACCOUNT_TAGS: [&str; 5] = [
    "NetLiquidation",
    "TotalCashValue",
    "AvailableFunds",
    "BuyingPower",
    "GrossPositionValue",
];

/// `None` for the short-sale actions, which the interface does not describe.
const fn side(action: Action) -> Option<Side> {
    match action {
        Action::Buy => Some(Side::Buy),
        Action::Sell => Some(Side::Sell),
        Action::SellShort | Action::SellLong => None,
    }
}

/// A holding.
pub fn position(p: &PositionRecord) -> Result<Position, Refusal> {
    Ok(Position {
        account: p.account.clone(),
        conid: p.conid,
        symbol: p.symbol.clone(),
        sec_type: p.sec_type.clone(),
        currency: p.currency.clone(),
        quantity: decimal_of(p.position)?,
        average_cost: decimal_of(p.average_cost)?,
    })
}

/// One account value; `None` for a tag the interface does not report.
pub fn account_value(row: &AccountRow) -> Result<Option<AccountValue>, Refusal> {
    if !ACCOUNT_TAGS.contains(&row.tag.as_str()) {
        return Ok(None);
    }
    let raw = row
        .value
        .parse()
        .map_err(|_| Refusal::new(&format!("{} is not an amount: {:?}", row.tag, row.value)))?;
    Ok(Some(AccountValue {
        account: row.account.clone(),
        tag: row.tag.clone(),
        amount: settled(raw, &row.currency, &row.tag)?,
        currency: row.currency.clone(),
    }))
}

/// An order from its record and, when the broker sent one, its latest status row (which says how
/// much is filled; a completed order has none and its state says the status).
pub fn order(o: &OrderRecord, status: Option<&OrderStatusRecord>) -> Result<Order, Refusal> {
    Ok(Order {
        client_order_id: o.order_ref.clone(),
        broker_order_id: o.order_id,
        perm_id: o.perm_id,
        account: o.account.clone(),
        conid: o.conid,
        symbol: o.symbol.clone(),
        side: side(o.action),
        quantity: decimal_of(o.total_quantity)?,
        order_type: o.order_type.clone(),
        limit_price: optional(o.limit_price)?,
        status: status.map_or(&o.state_status, |s| &s.status).clone(),
        filled: status.map(|s| decimal_of(s.filled)).transpose()?,
        remaining: status.map(|s| decimal_of(s.remaining)).transpose()?,
        average_fill_price: status
            .map(|s| optional(s.average_fill_price))
            .transpose()?
            .flatten(),
        // The broker's record does not hold it: the connector knows it from the place command.
        phase: None,
    })
}

/// A fill and, when the commission report has arrived, its commission.
pub fn execution(e: &ExecutionRecord, commission: Option<&CommissionRecord>) -> Result<Execution, Refusal> {
    Ok(Execution {
        execution_id: e.execution_id.clone(),
        client_order_id: e.order_ref.clone(),
        broker_order_id: e.order_id,
        perm_id: e.perm_id,
        account: e.account.clone(),
        conid: e.conid,
        symbol: e.symbol.clone(),
        side: Some(match e.side {
            FillSide::Bought => Side::Buy,
            FillSide::Sold => Side::Sell,
        }),
        shares: decimal_of(e.shares)?,
        price: decimal_of(e.price)?,
        exchange: e.exchange.clone(),
        time: e.time.clone(),
        commission: commission
            .map(|c| settled(decimal_of(c.commission)?, &c.currency, "commission"))
            .transpose()?,
        commission_currency: commission.map(|c| c.currency.clone()),
        // The connector knows both: the instrument from the place command, and how to read the
        // broker's time text.
        instrument: None,
        executed_at: None,
    })
}
