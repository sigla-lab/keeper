//! What a [`Live`](crate::Live) needs from Hyperliquid. Tests put something else in
//! its place.

use keeper_agent_key::AgentSigner;
use keeper_events::{Decimal, Funding, Timestamp};
use keeper_hyperliquid::{Action, Address, Cloid, L1Request, Network, OidOrCloid, Status};
use keeper_hyperliquid_client::{
    AccountState, Client, Event, Feed, FeedConfig, Fill, FundsMode, Leverage, Market, NamedAgent,
    OpenOrder, OrderState, ReadError, RequestLimit, Role, SendError, ServerTime,
};

/// Why an action is not sent that nobody wants any more.
pub const STOPPED: &str = "everything that opens something was stopped meanwhile";

type Read<T> = Result<T, ReadError>;

/// Hyperliquid, as one account sees it.
#[expect(
    async_fn_in_trait,
    reason = "everything runs on one thread, so the futures need not be `Send`"
)]
pub trait Exchange: 'static {
    type Events: Events;

    fn network(&self) -> Network;
    /// The address of the agent that signs.
    fn agent(&self) -> Address;

    /// Signs and sends an action, once. It may have to wait for its turn. If
    /// `is_wanted` says no by then, it is not sent.
    async fn send(
        &self,
        action: Action,
        nonce: u64,
        expires_after: Option<Timestamp>,
        is_wanted: impl Fn() -> bool,
    ) -> Result<Vec<Status>, SendError>;

    async fn time(&self) -> Read<ServerTime>;
    async fn order(&self, order: Cloid) -> Read<Option<OrderState>>;
    async fn open_orders(&self) -> Read<Vec<OpenOrder>>;
    async fn fills_since(&self, since: Timestamp) -> Read<Vec<Fill>>;
    /// Funding payments of the account, oldest first. Some can be there twice.
    async fn funding_since(&self, since: Timestamp) -> Read<Vec<Funding>>;
    async fn state(&self) -> Read<AccountState>;
    async fn spot_usdc(&self) -> Read<Decimal>;
    async fn request_limit(&self) -> Read<RequestLimit>;
    async fn funds_mode(&self) -> Read<FundsMode>;
    async fn mark_price(&self, market: &str) -> Read<Decimal>;
    async fn leverage(&self, market: &str) -> Read<Leverage>;
    async fn max_builder_fee(&self, builder: Address) -> Read<u32>;
    /// What Hyperliquid takes the agent for.
    async fn agent_role(&self) -> Read<Role>;
    /// The agents that the account has approved under a name.
    async fn named_agents(&self) -> Read<Vec<NamedAgent>>;
    async fn markets(&self) -> Read<Vec<Market>>;
    /// The account it is about.
    fn account(&self) -> Address;

    /// Starts to listen. `config.user` is [`Exchange::account`].
    fn listen(&self, config: FeedConfig) -> Self::Events;
}

/// What an [`Exchange`] reports by itself.
#[expect(
    async_fn_in_trait,
    reason = "everything runs on one thread, so the futures need not be `Send`"
)]
pub trait Events: 'static {
    /// Waits for the next event. Can be dropped without losing one. `None` if there
    /// will never be another.
    async fn next(&mut self) -> Option<Event>;
}

impl Events for Feed {
    async fn next(&mut self) -> Option<Event> {
        Self::next(self).await
    }
}

/// The real one.
pub struct Hyperliquid {
    client: Client,
    account: Address,
    agent: AgentSigner,
}

impl Hyperliquid {
    /// `client` has to be for the network of `agent`.
    #[must_use]
    pub const fn new(client: Client, account: Address, agent: AgentSigner) -> Self {
        Self {
            client,
            account,
            agent,
        }
    }
}

impl Exchange for Hyperliquid {
    type Events = Feed;

    fn network(&self) -> Network {
        self.agent.network()
    }

    fn agent(&self) -> Address {
        self.agent.address()
    }

    fn account(&self) -> Address {
        self.account
    }

    async fn send(
        &self,
        action: Action,
        nonce: u64,
        expires_after: Option<Timestamp>,
        is_wanted: impl Fn() -> bool,
    ) -> Result<Vec<Status>, SendError> {
        let turn = self.client.turn(&action).await;
        if !is_wanted() {
            return Err(SendError::NotSent(STOPPED.into()));
        }
        let request = L1Request {
            expires_after,
            ..L1Request::new(action, nonce)
        };
        turn.send(&self.agent.sign(&request)).await
    }

    async fn time(&self) -> Read<ServerTime> {
        self.client.time().await
    }

    async fn order(&self, order: Cloid) -> Read<Option<OrderState>> {
        let order = OidOrCloid::Cloid(order);
        self.client.order_status(self.account, order).await
    }

    async fn open_orders(&self) -> Read<Vec<OpenOrder>> {
        self.client.open_orders(self.account).await
    }

    async fn fills_since(&self, since: Timestamp) -> Read<Vec<Fill>> {
        self.client.fills_since(self.account, since).await
    }

    async fn funding_since(&self, since: Timestamp) -> Read<Vec<Funding>> {
        self.client.funding_since(self.account, since).await
    }

    async fn state(&self) -> Read<AccountState> {
        self.client.account_state(self.account).await
    }

    async fn spot_usdc(&self) -> Read<Decimal> {
        self.client.spot_usdc(self.account).await
    }

    async fn request_limit(&self) -> Read<RequestLimit> {
        self.client.request_limit(self.account).await
    }

    async fn funds_mode(&self) -> Read<FundsMode> {
        self.client.funds_mode(self.account).await
    }

    async fn mark_price(&self, market: &str) -> Read<Decimal> {
        self.client.mark_price(self.account, market).await
    }

    async fn leverage(&self, market: &str) -> Read<Leverage> {
        self.client.leverage(self.account, market).await
    }

    async fn max_builder_fee(&self, builder: Address) -> Read<u32> {
        self.client.max_builder_fee(self.account, builder).await
    }

    async fn agent_role(&self) -> Read<Role> {
        self.client.role(self.agent.address()).await
    }

    async fn named_agents(&self) -> Read<Vec<NamedAgent>> {
        self.client.named_agents(self.account).await
    }

    async fn markets(&self) -> Read<Vec<Market>> {
        self.client.markets().await
    }

    fn listen(&self, config: FeedConfig) -> Feed {
        self.client.feed(config)
    }
}
