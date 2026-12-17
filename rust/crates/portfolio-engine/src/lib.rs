#![doc = include_str!("../README.md")]

mod accounting;
mod fill;
mod report;
mod settings;
mod state;

pub use accounting::{
    AccountingError, AccountingId, AccountingInput, AccountingKind, AccountingRefusal, AdoptionChange,
    AdoptionTerms, Alert, Confirmation, Refused, accounting, fee_timer,
};
pub use fill::{BookingError, FillError, Output, PortfolioChange, fill};
pub use portfolio::{
    AdoptedLot, Adoption, CashConversion, ConversionChange, ConversionLeg, FeeChange, MovementChange,
    ReportedPosition,
};
pub use report::{
    Agreement, Classification, Comparing, Defect, Difference, ForeignClass, ReportEnd, ReportFault,
    ReportFinding, ReportResult, ReportRow, ReportState, ReportSummary, SavedReport, Session, report_begin,
    report_continue, report_end, report_end_with_trade_hold, report_row, report_timer,
};
pub use settings::{
    BookSettings, CashSettings, LimitSettings, ReportCapacity, Settings, SettingsError, SourceSettings,
};
pub use state::PortfolioState;
