//! Keeps numbers from outside in the range that can be calculated with.
//!
//! [`Decimal`] holds up to about 7.9e28 and panics when a result is larger. A
//! number like that in the event log would end the program again at every start. So
//! everything Hyperliquid reports is looked at before it gets into the log or the
//! ledger.
//!
//! Within the limits below, the ledger can add up ten thousand of the largest
//! trades there are and still multiply the result with another number.

use keeper_events::{Decimal, EventPayload, Position};

/// For prices, sizes, fees and their products. A trillion is more than the open
/// interest of all of Hyperliquid in USDC, and more units than any perpetual has.
const LARGEST: Decimal = Decimal::from_parts(0xd4a5_1000, 0xe8, 0, false, 0);
/// Hyperliquid has at most 8 decimals. Dividing by something much smaller can also
/// give a result that is too large.
const MOST_DECIMALS: u32 = 12;

/// Says what is wrong with an event, if anything is.
pub fn check(payload: &EventPayload) -> Result<(), String> {
    match payload {
        EventPayload::Start(start) => check_positions(&start.positions),
        EventPayload::CandleClosed(candle) => {
            for (name, number) in [
                ("open", candle.open),
                ("high", candle.high),
                ("low", candle.low),
                ("close", candle.close),
            ] {
                check_number(name, number)?;
            }
            Ok(())
        }
        EventPayload::Quote(quote) => check_number("mark price", quote.mark_price),
        EventPayload::OrderUpdate(update) => check_number("size", update.remaining_size),
        EventPayload::Fill(fill) => {
            check_product(("price", fill.price), ("size", fill.size))?;
            if fill.fee_token == "USDC" {
                return check_amount("fee", fill.fee);
            }
            // Spot fees can be in the coin.
            check_product(("price", fill.price), ("fee", fill.fee))
        }
        EventPayload::Funding(funding) => check_amount("funding", funding.amount),
        EventPayload::Liquidation(exit) => {
            check_product(("price", exit.price), ("size", exit.size))?;
            check_amount("gross profit", exit.gross_pnl)?;
            check_amount("forfeited margin", exit.forfeited_margin)
        }
        EventPayload::Reconciled { .. }
        | EventPayload::Stop(_)
        | EventPayload::IntentResult(_)
        | EventPayload::TimerFired(_)
        | EventPayload::TimerMissed(_) => Ok(()),
    }
}

pub fn check_positions(positions: &[Position]) -> Result<(), String> {
    positions.iter().try_for_each(|position| {
        check_product(
            ("entry price", position.entry_price),
            ("position", position.size),
        )
    })
}

// Products of size, price and a rate may have more than twelve decimal places.
fn check_amount(name: &str, number: Decimal) -> Result<(), String> {
    if number.abs() <= LARGEST {
        Ok(())
    } else {
        Err(format!("{name} {number}"))
    }
}

pub fn check_number(name: &str, number: Decimal) -> Result<(), String> {
    if number.abs() <= LARGEST && number.normalize().scale() <= MOST_DECIMALS {
        Ok(())
    } else {
        Err(format!("{name} {number}"))
    }
}

fn check_product((first, a): (&str, Decimal), (second, b): (&str, Decimal)) -> Result<(), String> {
    check_number(first, a)?;
    check_number(second, b)?;
    // Both are small enough for this.
    if (a * b).abs() <= LARGEST {
        Ok(())
    } else {
        Err(format!("{first} {a} with {second} {b}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn the_limit_is_a_trillion() {
        assert_eq!(LARGEST, number("1000000000000"));
    }

    #[test]
    fn only_numbers_that_can_be_real_pass() {
        for good in ["0", "-1000000000000", "0.00000001", "65432.1"] {
            assert!(check_number("size", number(good)).is_ok(), "{good}");
        }
        for bad in [
            "1000000000000.1",
            "-1000000000001",
            "79228162514264337593543950335",
            "0.0000000000001",
        ] {
            assert!(check_number("size", number(bad)).is_err(), "{bad}");
        }
        let million = ("size", number("1000001"));
        assert!(check_product(million, ("price", number("999999"))).is_ok());
        assert!(check_product(million, ("price", number("1000000"))).is_err());
    }
}
