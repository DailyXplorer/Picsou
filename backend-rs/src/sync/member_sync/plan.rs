//! Ordered imports for a single member. A scoped trigger must opt into each
//! source explicitly, even when that source is already scheduled.

use crate::ledger::sidecar::SidecarBank;
use crate::sync::{ibkr, louve, simplefin, wise, yomoni};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Connector {
    Bank(SidecarBank),
    Revolut,
    Degiro,
}

impl Connector {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Bank(bank) => bank.source(),
            Self::Revolut => "revolut",
            Self::Degiro => "degiro",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Direct(Connector),
    EnableBanking,
    EnableBankingRetry,
    Ibkr,
    SimpleFin,
    Wise,
    Yomoni,
    Exchanges,
    Wallets,
    Finary,
    Louve,
}

impl From<SidecarBank> for Source {
    fn from(bank: SidecarBank) -> Self {
        Self::Direct(Connector::Bank(bank))
    }
}

impl From<Connector> for Source {
    fn from(connector: Connector) -> Self {
        Self::Direct(connector)
    }
}

impl Source {
    /// Whose connection a step works for: a retry belongs to the bank it retries.
    pub(crate) const fn connection(self) -> Self {
        match self {
            Self::EnableBankingRetry => Self::EnableBanking,
            source => source,
        }
    }

    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Direct(connector) => connector.id(),
            Self::EnableBanking => "enable-banking",
            Self::EnableBankingRetry => "enable-banking-retry",
            Self::Ibkr => ibkr::SOURCE,
            Self::SimpleFin => simplefin::SOURCE,
            Self::Wise => wise::SOURCE,
            Self::Yomoni => yomoni::SOURCE,
            Self::Exchanges => "crypto-exchanges",
            Self::Wallets => "wallets",
            Self::Finary => "finary",
            Self::Louve => louve::service::SOURCE,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Full,
    Banks,
    Brokers,
    CryptoExchanges,
    CryptoWallets,
}

/// Each step runs in a full sync. The second column names the narrowest
/// trigger allowed to run it. Revolut must own the IBAN before the Enable
/// Banking fallback matches it and refreshes the balance and uid.
pub(crate) const PLAN: &[(Source, Scope)] = {
    use Connector::{Degiro, Revolut};
    use Scope::*;
    use SidecarBank::*;
    use Source::*;

    const fn bank(bank: SidecarBank) -> Source {
        Direct(Connector::Bank(bank))
    }

    &[
        (Direct(Revolut), Full),
        (EnableBanking, Banks),
        (EnableBankingRetry, Banks),
        (bank(TradeRepublic), Brokers),
        (bank(Bourso), Brokers),
        (bank(BourseDirect), Brokers),
        (bank(Amundi), Brokers),
        (bank(Fortuneo), Brokers),
        (bank(Amex), Brokers),
        (Ibkr, Brokers),
        (SimpleFin, Banks),
        (Wise, Banks),
        (Yomoni, Brokers),
        (Exchanges, CryptoExchanges),
        (Wallets, CryptoWallets),
        (Finary, Full),
        (Direct(Degiro), Brokers),
        (bank(Cmes), Brokers),
        (bank(Cic), Full),
        (bank(Corum), Brokers),
        (bank(Natixis), Brokers),
        (bank(Linxea), Full),
        (bank(CaisseEpargne), Full),
        (bank(BanquePopulaire), Full),
        (bank(Lbp), Brokers),
        (bank(Bnp), Brokers),
        (bank(Bricks), Brokers),
        (bank(PremiereBrique), Full),
        (bank(Sofidy), Brokers),
        (Louve, Full),
    ]
};

/// Stable source ids for callers that inspect the schedule by name.
pub const CANONICAL_ORDER: &[&str] = &{
    let mut ids = [""; PLAN.len()];
    let mut i = 0;
    while i < PLAN.len() {
        ids[i] = PLAN[i].0.id();
        i += 1;
    }
    ids
};
