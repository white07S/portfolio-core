#![expect(clippy::expect_used, reason = "test helpers fail the test on a bad literal")]

use clock::Timestamp;
use ids::InstrumentId;
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Price, Quantity, Size};
use rust_decimal::Decimal;

fn header() -> Header {
    Header::new(
        InstrumentId::new("EXAMPLE").expect("valid test instrument"),
        SourceTag::new(7),
        Timestamp::from_unix_nanos(101),
        Timestamp::from_unix_nanos(103),
    )
}

fn price(value: i64) -> Price {
    Price::from_decimal(Decimal::from(value)).expect("test price fits")
}

#[test]
fn types_are_copy_and_sizes_are_pinned() {
    fn assert_copy<T: Copy>() {}
    assert_copy::<SourceTag>();
    assert_copy::<Header>();
    assert_copy::<Aggressor>();
    assert_copy::<Trade>();
    assert_copy::<Quote>();
    assert_copy::<Bar>();

    assert_eq!(size_of::<SourceTag>(), 2);
    assert_eq!(size_of::<Header>(), 56);
    assert_eq!(size_of::<Aggressor>(), 1);
    assert_eq!(size_of::<Trade>(), 80);
    assert_eq!(size_of::<Quote>(), 104);
    assert_eq!(size_of::<Bar>(), 104);
}

#[test]
fn source_tags_preserve_the_full_u16_range() {
    for raw in [0, 1, u16::MAX] {
        assert_eq!(SourceTag::new(raw).get(), raw);
    }
}

#[test]
fn header_preserves_source_and_both_nanosecond_times() {
    let header = header();
    assert_eq!(header.instrument, InstrumentId::new("EXAMPLE").unwrap());
    assert_eq!(header.source, SourceTag::new(7));
    assert_eq!(header.event_time.unix_nanos(), 101);
    assert_eq!(header.receive_time.unix_nanos(), 103);
}

#[test]
fn trades_preserve_each_aggressor_and_exact_values() {
    let price = Price::from_decimal(Decimal::new(-123_456_789, 9)).unwrap();
    let quantity = Quantity::from_decimal(Decimal::new(1, 9)).unwrap();
    for aggressor in [Aggressor::Buy, Aggressor::Sell, Aggressor::Unknown] {
        let trade = Trade::new(header(), price, quantity, aggressor);
        assert_eq!(trade.header, header());
        assert_eq!(trade.price, price);
        assert_eq!(trade.quantity, quantity);
        assert_eq!(trade.aggressor, aggressor);
    }
}

#[test]
fn quotes_preserve_empty_sides_and_leave_crossing_to_the_data_port() {
    let quantity = Quantity::from_decimal(Decimal::ONE).unwrap();
    for bid in [None, Some((price(2), quantity))] {
        for ask in [None, Some((price(1), quantity))] {
            let quote = Quote::new(header(), bid, ask);
            assert_eq!(quote.header, header());
            assert_eq!(quote.bid, bid);
            assert_eq!(quote.ask, ask);
        }
    }
}

#[test]
fn bars_preserve_fields_and_leave_cross_field_checks_to_the_data_port() {
    // Deliberately inverted times and prices: validation is a separate boundary.
    let header = Header::new(
        header().instrument,
        SourceTag::new(7),
        Timestamp::from_unix_nanos(103),
        Timestamp::from_unix_nanos(101),
    );
    let open_time = Timestamp::from_unix_nanos(105);
    for volume in [Size::ZERO, Size::from_decimal(Decimal::new(1, 9)).unwrap()] {
        let bar = Bar::new(header, open_time, price(4), price(1), price(3), price(2), volume);
        assert_eq!(bar.header, header);
        assert_eq!(bar.open_time, open_time);
        assert_eq!(bar.open, price(4));
        assert_eq!(bar.high, price(1));
        assert_eq!(bar.low, price(3));
        assert_eq!(bar.close, price(2));
        assert_eq!(bar.volume, volume);
    }
}

#[test]
#[expect(
    clippy::type_complexity,
    reason = "pin the public constructor signatures explicitly"
)]
fn constructors_require_typed_fields() {
    let _: fn(InstrumentId, SourceTag, Timestamp, Timestamp) -> Header = Header::new;
    let _: fn(Header, Price, Quantity, Aggressor) -> Trade = Trade::new;
    let _: fn(Header, Option<(Price, Quantity)>, Option<(Price, Quantity)>) -> Quote = Quote::new;
    let _: fn(Header, Timestamp, Price, Price, Price, Price, Size) -> Bar = Bar::new;
}
