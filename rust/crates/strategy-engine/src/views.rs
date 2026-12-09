//! What a callback may read besides market data: its own orders, the account books of its
//! permitted accounts and its attributed positions. The node fills them; a strategy cannot
//! change any of them.

use ids::{ClientOrderId, InstrumentId, StrategyTag};
use orders::{Order, Scope};
use portfolio::Book;
use rust_decimal::Decimal;

/// An order and the strategy that placed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedOrder {
    pub strategy: StrategyTag,
    pub order: Order,
}

/// The net position of one strategy in one instrument of one account, as risk attributes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributedPosition {
    pub strategy: StrategyTag,
    pub account: Scope,
    pub instrument: InstrumentId,
    pub quantity: Decimal,
}

/// What the turn gives every callback to read. It is empty until the node fills it; the
/// attribution stays empty until risk's attributed positions are composed in.
#[derive(Debug, Clone, Copy, Default)]
pub struct Views<'a> {
    pub orders: &'a [PlacedOrder],
    pub books: &'a [&'a Book],
    pub attribution: &'a [AttributedPosition],
}

/// The orders the strategy placed itself.
#[derive(Debug, Clone, Copy)]
pub struct OwnOrders<'a> {
    pub(crate) tag: StrategyTag,
    pub(crate) all: &'a [PlacedOrder],
}

impl<'a> OwnOrders<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a Order> + use<'a> {
        let tag = self.tag;
        self.all
            .iter()
            .filter(move |placed| placed.strategy == tag)
            .map(|placed| &placed.order)
    }

    #[must_use]
    pub fn get(&self, id: &ClientOrderId) -> Option<&'a Order> {
        self.iter().find(|order| order.client_order_id() == id)
    }
}

/// The account books of the accounts the strategy is registered for. Another account's book is
/// not visible.
#[derive(Debug, Clone, Copy)]
pub struct Accounts<'a> {
    pub(crate) permitted: &'a [Scope],
    pub(crate) books: &'a [&'a Book],
}

impl<'a> Accounts<'a> {
    #[must_use]
    pub fn book(&self, account: &Scope) -> Option<&'a Book> {
        if self.permitted.binary_search(account).is_err() {
            return None;
        }
        self.books.iter().copied().find(|book| book.scope() == account)
    }
}

/// The positions risk attributes to the strategy.
#[derive(Debug, Clone, Copy)]
pub struct Attribution<'a> {
    pub(crate) tag: StrategyTag,
    pub(crate) all: &'a [AttributedPosition],
}

impl<'a> Attribution<'a> {
    pub fn positions(&self) -> impl Iterator<Item = &'a AttributedPosition> + use<'a> {
        let tag = self.tag;
        self.all.iter().filter(move |position| position.strategy == tag)
    }
}
