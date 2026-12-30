//! The same calculation checks a deployment and supplies the preview vectors.

use keeper_strategy_sdk::strategy::MarketClass;
use keeper_strategy_sdk::{Decimal, ceil_price, decimal, floor_price, floor_size};
use serde::{Deserialize, Deserializer, Serialize, de::Error};

// The manifest already checks this for deployments. The native preview
// accepts the same syntax and must also reject values that would round.
fn exact<'de, D: Deserializer<'de>>(de: D) -> Result<Decimal, D::Error> {
    let text = String::deserialize(de)?;
    let unsigned = text.strip_prefix('-').unwrap_or(&text);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || (whole.len() > 1 && whole.starts_with('0')) || !digits(fraction) {
        return Err(D::Error::custom("expected a decimal string"));
    }
    decimal(&text).map_err(D::Error::custom)
}

const BUILDER: Decimal = Decimal::from_parts(1, 0, 0, false, 4);
const MIN_NOTIONAL: Decimal = Decimal::from_parts(11, 0, 0, false, 0);
const MAX_AMOUNT: Decimal = Decimal::from_parts(0xd4a5_1000, 0xe8, 0, false, 0);
const STOP_OVERFLOW: &str = "The stop value is too large to calculate liquidation";

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Long,
    Short,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    pub market: String,
    pub direction: Direction,
    #[serde(deserialize_with = "exact")]
    pub lower: Decimal,
    #[serde(deserialize_with = "exact")]
    pub upper: Decimal,
    grids: u32,
    #[serde(deserialize_with = "exact")]
    investment: Decimal,
    pub leverage: u32,
    #[serde(deserialize_with = "exact")]
    pub stop_loss: Decimal,
    #[serde(deserialize_with = "exact")]
    entry_slippage: Decimal,
    pub market_size_decimals: u32,
    pub market_max_leverage: u32,
    #[serde(deserialize_with = "exact")]
    maker_rate: Decimal,
    #[serde(deserialize_with = "exact")]
    taker_rate: Decimal,
    #[serde(deserialize_with = "exact")]
    tier_2_notional: Decimal,
    tier_2_max_leverage: u32,
    #[serde(deserialize_with = "exact")]
    tier_3_notional: Decimal,
    tier_3_max_leverage: u32,
}

#[derive(Debug, Serialize)]
pub struct Estimate {
    pub lines: Vec<Decimal>,
    pub size: Decimal,
    max_position: Decimal,
    margin: Decimal,
    reserved_margin: Decimal,
    net_per_grid: Vec<Decimal>,
    entry_taker_net_per_grid: Vec<Decimal>,
    exit_taker_net_per_grid: Vec<Decimal>,
    both_taker_net_per_grid: Vec<Decimal>,
    liquidation_price: Option<Decimal>,
    stop_loss_usdc: Decimal,
    max_drawdown_percent: Decimal,
    max_open_orders: u32,
}

impl Params {
    fn check_inputs(&self) -> Result<(), String> {
        if self.market.is_empty() || self.market.contains([':', '@', '/']) {
            return Err("Choose a main perp market".into());
        }
        if !(2..=100).contains(&self.grids) {
            return Err("The grid count must be between 2 and 100".into());
        }
        if self.market_size_decimals > 6 {
            return Err("Invalid size precision".into());
        }
        if self.lower <= Decimal::ZERO
            || self.stop_loss <= Decimal::ZERO
            || self.investment <= Decimal::ZERO
        {
            return Err("Prices and investment must be positive".into());
        }
        if self.upper <= self.lower {
            return Err("The upper price must be above the lower price".into());
        }
        if self.upper > MAX_AMOUNT || self.stop_loss > MAX_AMOUNT || self.investment > MAX_AMOUNT {
            return Err("Prices and investment must not exceed one trillion".into());
        }
        if self.entry_slippage < Decimal::new(1, 2) || self.entry_slippage > Decimal::from(5) {
            return Err("Entry slippage must be between 0.01 and 5 percent".into());
        }
        if [self.lower, self.upper, self.stop_loss]
            .into_iter()
            .any(|price| self.floor(price) != price)
        {
            return Err("The bounds and stop must match the market price precision".into());
        }
        if match self.direction {
            Direction::Long => self.stop_loss >= self.lower,
            Direction::Short => self.stop_loss <= self.upper,
        } {
            return Err("The stop must be outside the grid on the loss side".into());
        }
        if self.leverage == 0
            || self.leverage > self.market_max_leverage
            || self.market_max_leverage > 40
        {
            return Err("Choose a leverage within the market limit".into());
        }
        if [self.maker_rate, self.taker_rate]
            .into_iter()
            .any(|rate| rate.abs() >= Decimal::ONE)
        {
            return Err("Fee rates must be fractions of the trade value".into());
        }
        Ok(())
    }

    pub fn entry_limit(&self, price: Decimal) -> Decimal {
        let slippage = self.entry_slippage / Decimal::ONE_HUNDRED;
        match self.direction {
            Direction::Long => self.floor(price * (Decimal::ONE + slippage)),
            Direction::Short => ceil_price(
                price * (Decimal::ONE - slippage),
                MarketClass::Perp,
                self.market_size_decimals,
            ),
        }
    }

    fn floor(&self, price: Decimal) -> Decimal {
        floor_price(price, MarketClass::Perp, self.market_size_decimals)
    }

    fn lines(&self) -> Result<Vec<Decimal>, String> {
        let lines: Vec<_> = (0..=self.grids)
            .map(|i| {
                let price = self.lower
                    + (self.upper - self.lower) * Decimal::from(i) / Decimal::from(self.grids);
                self.floor(price).normalize()
            })
            .collect();
        if lines.windows(2).any(|line| line[0] == line[1]) {
            return Err("Grid lines overlap after rounding".into());
        }
        Ok(lines)
    }

    fn tiers(&self) -> Result<Vec<(Decimal, u32)>, String> {
        let mut tiers = vec![(Decimal::ZERO, self.market_max_leverage)];
        for (threshold, limit) in [
            (self.tier_2_notional, self.tier_2_max_leverage),
            (self.tier_3_notional, self.tier_3_max_leverage),
        ] {
            if threshold.is_zero() && limit == 0 {
                continue;
            }
            let (previous, max) = tiers[tiers.len() - 1];
            if threshold <= previous
                || threshold > MAX_AMOUNT
                || limit == 0
                || limit >= max
                || (tiers.len() == 1 && self.tier_2_notional.is_zero())
            {
                return Err("Invalid margin tier thresholds or leverage limits".into());
            }
            tiers.push((threshold, limit));
        }
        Ok(tiers)
    }

    pub fn plan(&self) -> Result<Estimate, String> {
        self.check_inputs()?;
        let tiers = self.tiers()?;
        let lines = self.lines()?;
        let count = Decimal::from(self.grids);
        let leverage = Decimal::from(self.leverage);
        let sign = if self.direction == Direction::Long {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        // A buy can pay the IOC limit. A sell can reserve at the mark even
        // when its limit is lower. Size for the worst case across the range.
        let worst = if sign.is_sign_positive() {
            self.upper * (Decimal::ONE + self.entry_slippage / Decimal::ONE_HUNDRED)
        } else {
            self.upper
        };
        let reserve_per_unit = worst * count;
        let budget = self.investment * leverage;
        let size = floor_size(budget / reserve_per_unit, self.market_size_decimals).normalize();
        if size.is_zero() || size * reserve_per_unit > budget {
            return Err("The investment cannot cover the margin for one lot per grid".into());
        }
        if size * self.lower < MIN_NOTIONAL {
            return Err("Each grid must be worth at least 11 USDC at the lower price".into());
        }
        if sign.is_sign_positive() && size * self.stop_loss < MIN_NOTIONAL {
            return Err("Each grid must be worth at least 11 USDC at the stop".into());
        }
        let max_position = size * count;
        let reserved = size * reserve_per_unit;
        if tiers
            .iter()
            .any(|(threshold, limit)| reserved >= *threshold && self.leverage > *limit)
        {
            return Err("The full position exceeds the leverage allowed by its margin tier".into());
        }
        let maker = self.maker_rate + BUILDER;
        let taker = self.taker_rate + BUILDER;
        let mut notional = Decimal::ZERO;
        let mut net_per_grid = Vec::with_capacity(self.grids as usize);
        let mut entry_taker_net_per_grid = Vec::with_capacity(self.grids as usize);
        let mut exit_taker_net_per_grid = Vec::with_capacity(self.grids as usize);
        let mut both_taker_net_per_grid = Vec::with_capacity(self.grids as usize);
        for prices in lines.windows(2) {
            let (entry, exit) = if sign.is_sign_positive() {
                (prices[0], prices[1])
            } else {
                (prices[1], prices[0])
            };
            notional += entry * size;
            let net = |open_rate: Decimal, close_rate: Decimal| {
                (size * ((exit - entry) * sign - (entry * open_rate + exit * close_rate)))
                    .normalize()
            };
            let resting = net(maker, maker);
            if resting <= Decimal::ZERO {
                return Err("Every grid must make a profit after both fees".into());
            }
            net_per_grid.push(resting);
            entry_taker_net_per_grid.push(net(taker, maker));
            exit_taker_net_per_grid.push(net(maker, taker));
            both_taker_net_per_grid.push(net(taker, taker));
        }
        let margin = notional / leverage;
        let collateral = margin - notional * maker;
        let liquidation_price = liquidation(&tiers, notional, max_position, collateral, sign);
        let stop_value = self
            .stop_loss
            .checked_mul(max_position)
            .ok_or(STOP_OVERFLOW)?;
        if !stop_is_safe(&tiers, leverage, notional, stop_value, maker, sign)
            .ok_or(STOP_OVERFLOW)?
        {
            return Err("The stop must come before liquidation".into());
        }
        let loss = (notional - stop_value) * sign + notional * maker + stop_value * taker;
        let drawdown = (loss / self.investment * Decimal::ONE_HUNDRED + Decimal::from(5))
            .min(Decimal::ONE_HUNDRED);
        Ok(Estimate {
            lines,
            size,
            max_position: max_position.normalize(),
            margin: margin.round_dp(12).normalize(),
            reserved_margin: (reserved / leverage).round_dp(12).normalize(),
            net_per_grid,
            entry_taker_net_per_grid,
            exit_taker_net_per_grid,
            both_taker_net_per_grid,
            liquidation_price: liquidation_price.map(|price| price.round_dp(12).normalize()),
            stop_loss_usdc: loss.normalize(),
            max_drawdown_percent: drawdown.round_dp(12).normalize(),
            max_open_orders: self.grids * 2 + 2,
        })
    }
}

/// Compare equity with maintenance at the stop itself. Scale both by a
/// common denominator so even a repeating rate such as 1/6 preserves ties.
/// Entry is bounded by the budget, but a short stop can be far above it.
fn stop_is_safe(
    tiers: &[(Decimal, u32)],
    leverage: Decimal,
    entry: Decimal,
    stop: Decimal,
    maker: Decimal,
    sign: Decimal,
) -> Option<bool> {
    let scale = tiers
        .iter()
        .fold(Decimal::TWO * leverage, |scale, (_, limit)| {
            scale * Decimal::from(*limit)
        });
    let collateral = entry * (scale / leverage) - entry * maker * scale;
    let change = (sign * (stop - entry)).checked_mul(scale)?;
    let equity = collateral.checked_add(change)?;
    let mut maintenance = Decimal::ZERO;
    for (i, &(lower, limit)) in tiers.iter().enumerate() {
        if stop <= lower {
            break;
        }
        let upper = tiers.get(i + 1).map_or(stop, |(next, _)| stop.min(*next));
        let amount = (upper - lower).checked_mul(scale / Decimal::from(2 * limit))?;
        maintenance = maintenance.checked_add(amount)?;
    }
    Some(equity > maintenance)
}

/// Solve for the notional at which isolated equity equals maintenance.
/// Each tier changes the slope while the deduction keeps maintenance continuous.
fn liquidation(
    tiers: &[(Decimal, u32)],
    entry: Decimal,
    size: Decimal,
    collateral: Decimal,
    sign: Decimal,
) -> Option<Decimal> {
    let mut previous = Decimal::ZERO;
    let mut deduction = Decimal::ZERO;
    let mut price = Decimal::ZERO;
    for &(threshold, limit) in tiers {
        if price * size <= threshold && !threshold.is_zero() {
            break;
        }
        let rate = Decimal::ONE / Decimal::from(2 * limit);
        deduction += threshold * (rate - previous);
        price = (entry - sign * (collateral + deduction)) / (size * (Decimal::ONE - sign * rate));
        previous = rate;
    }
    (price > Decimal::ZERO).then_some(price)
}
