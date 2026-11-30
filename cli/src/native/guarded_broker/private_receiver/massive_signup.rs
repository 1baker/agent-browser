//! Offline coordinator for the frozen Massive v1 private conversation.

use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Attempt<'a> {
    pub(super) attempt: &'a str,
    pub(super) origin: &'a str,
    pub(super) profile: &'a str,
    pub(super) target: &'a str,
    pub(super) generation: &'a str,
    pub(super) deadline: &'a str,
    pub(super) peer_binding: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultStatus {
    KeyPublished,
    Hold,
    Unknown,
}

#[derive(Clone, Copy)]
enum Claim {
    New,
    Refused,
    Unknown,
}

#[derive(Clone, Copy)]
enum Registration {
    Registered,
    VerificationRequired,
    Refused,
    Unknown,
}

struct Plan<'a> {
    attempt: Attempt<'a>,
    name: &'a str,
    currency: &'a str,
    cents: u64,
    no_payment: bool,
    no_conversion: bool,
    challenges_clear: bool,
}

struct Offer<'a> {
    url: &'a str,
    policies_verified: bool,
    plan: Plan<'a>,
}

struct PreSubmitOffer<'a> {
    offer: Offer<'a>,
    evidence_sha256: &'a str,
    current_pre_submit_capture_verified: bool,
}

struct Account<'a> {
    evidence_ref: &'a str,
    plan: Plan<'a>,
}

/// A local owner adapter must authenticate the peer and verify actual currentness.
/// It must hold that authority through each effect under the original phase.
/// A claim is durable and shared by all attempts to construct this peer.
/// Offer and account observations come from separate owner-qualified sources.
trait Owner<'a> {
    fn current(&mut self, attempt: &Attempt<'a>) -> bool;
    fn offer(&mut self, attempt: &Attempt<'a>) -> Option<Offer<'a>>;
    fn claim(&mut self, attempt: &Attempt<'a>) -> Claim;
    fn exchange(&mut self, attempt: &Attempt<'a>, request: &[u8]) -> Option<Vec<u8>>;
    /// Read the public price after staging and record its hash under the original attempt.
    fn capture_pre_submit_offer(&mut self, attempt: &Attempt<'a>) -> Option<PreSubmitOffer<'a>>;
    /// Rejoin the exact retained capture while guarding the one original submit.
    fn submit(
        &mut self,
        attempt: &Attempt<'a>,
        password: &[u8],
        price_evidence_sha256: &str,
    ) -> Registration;
    fn use_verification_file(&mut self, attempt: &Attempt<'a>) -> Registration;
    fn account(&mut self, attempt: &Attempt<'a>) -> Option<Account<'a>>;
    fn capture_key(&mut self, attempt: &Attempt<'a>) -> Option<Vec<u8>>;
}

const VERSION: &str = "massive-stock-basic-private/v1";
const ORIGIN: &str = "https://massive.com";
const PRICE_URL: &str = "https://massive.com/pricing?product=stocks";
const HEADER_LEN: usize = 95;
const MAX_BODY_LEN: usize = 65_536;

fn valid_reference(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Attempt<'_> {
    pub(super) fn is_valid(&self) -> bool {
        self.origin == ORIGIN
            && is_sha256(self.generation)
            && [self.attempt, self.profile, self.target, self.deadline]
                .into_iter()
                .all(valid_reference)
    }

    fn context_digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        for value in [
            VERSION,
            self.attempt,
            self.origin,
            self.profile,
            self.target,
            self.generation,
            self.deadline,
        ] {
            digest.update((value.len() as u16).to_be_bytes());
            digest.update(value.as_bytes());
        }
        digest.finalize().into()
    }
}

impl Plan<'_> {
    fn allows(&self, attempt: &Attempt<'_>) -> bool {
        &self.attempt == attempt
            && self.name == "Stocks Basic"
            && self.currency == "USD"
            && self.cents == 0
            && self.no_payment
            && self.no_conversion
            && self.challenges_clear
    }
}

impl Offer<'_> {
    fn allows(&self, attempt: &Attempt<'_>) -> bool {
        self.url == PRICE_URL && self.policies_verified && self.plan.allows(attempt)
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Password = 1,
    Key = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Terminal {
    PasswordStaged,
    KeyPublished,
    Hold,
    Unknown,
}

struct Request {
    kind: u8,
    phase: Phase,
    sequence: u64,
    effect_sequence: u64,
}

impl Request {
    const STAGE: Self = Self {
        kind: 1,
        phase: Phase::Password,
        sequence: 1,
        effect_sequence: 1,
    };
    const PUBLISH: Self = Self {
        kind: 2,
        phase: Phase::Key,
        sequence: 2,
        effect_sequence: 2,
    };

    fn encode(&self, attempt: &Attempt<'_>, body: &[u8]) -> Vec<u8> {
        self.frame(attempt, self.kind, 0, 0, body)
    }

    fn decode_terminal(&self, attempt: &Attempt<'_>, frame: &[u8]) -> Option<Terminal> {
        let status = *frame.get(10)?;
        if frame.len() != 4 + HEADER_LEN
            || frame != self.frame(attempt, 128, status, self.sequence, &[])
        {
            return None;
        }

        match (self.phase, status) {
            (Phase::Password, 1) => Some(Terminal::PasswordStaged),
            (Phase::Key, 2) => Some(Terminal::KeyPublished),
            (_, 3) => Some(Terminal::Hold),
            (_, 4) => Some(Terminal::Unknown),
            _ => None,
        }
    }

    fn frame(
        &self,
        attempt: &Attempt<'_>,
        kind: u8,
        status: u8,
        reply_to: u64,
        body: &[u8],
    ) -> Vec<u8> {
        let length = HEADER_LEN + body.len();
        let mut frame = Vec::with_capacity(4 + length);
        frame.extend_from_slice(&(length as u32).to_be_bytes());
        frame.extend_from_slice(b"MSB1");
        frame.extend_from_slice(&[kind, self.phase as u8, status]);
        frame.extend_from_slice(&self.sequence.to_be_bytes());
        frame.extend_from_slice(&reply_to.to_be_bytes());
        frame.extend_from_slice(&self.effect_sequence.to_be_bytes());
        frame.extend_from_slice(&attempt.context_digest());
        frame.extend_from_slice(&attempt.peer_binding);
        frame.extend_from_slice(body);
        frame
    }

    fn exchange<'a>(
        &self,
        owner: &mut impl Owner<'a>,
        attempt: &Attempt<'a>,
        body: &[u8],
    ) -> Terminal {
        if !owner.current(attempt) {
            return Terminal::Hold;
        }
        let request = self.encode(attempt, body);
        let reply = owner.exchange(attempt, &request);
        if !owner.current(attempt) {
            return Terminal::Unknown;
        }
        reply
            .and_then(|frame| self.decode_terminal(attempt, &frame))
            .unwrap_or(Terminal::Unknown)
    }
}

fn run<'a>(owner: &mut impl Owner<'a>, attempt: &Attempt<'a>, password: &[u8]) -> ResultStatus {
    if !attempt.is_valid()
        || password.is_empty()
        || password.len() > MAX_BODY_LEN
        || !owner.current(attempt)
    {
        return ResultStatus::Hold;
    }

    let Some(offer) = owner.offer(attempt) else {
        return ResultStatus::Hold;
    };
    if !offer.allows(attempt) || !owner.current(attempt) {
        return ResultStatus::Hold;
    }
    match owner.claim(attempt) {
        Claim::New => {}
        Claim::Refused => return ResultStatus::Hold,
        Claim::Unknown => return ResultStatus::Unknown,
    }

    match Request::STAGE.exchange(owner, attempt, password) {
        Terminal::PasswordStaged => {}
        Terminal::Hold => return ResultStatus::Hold,
        _ => return ResultStatus::Unknown,
    }
    if !owner.current(attempt) {
        return ResultStatus::Hold;
    }
    let Some(price) = owner.capture_pre_submit_offer(attempt) else {
        return ResultStatus::Hold;
    };
    if !price.current_pre_submit_capture_verified
        || !is_sha256(price.evidence_sha256)
        || !price.offer.allows(attempt)
        || !owner.current(attempt)
    {
        return ResultStatus::Hold;
    }
    let mut registration = owner.submit(attempt, password, price.evidence_sha256);
    if !owner.current(attempt) {
        return ResultStatus::Unknown;
    }
    if matches!(registration, Registration::VerificationRequired) {
        registration = owner.use_verification_file(attempt);
        if !owner.current(attempt) {
            return ResultStatus::Unknown;
        }
    }
    match registration {
        Registration::Registered => {}
        Registration::Refused | Registration::VerificationRequired => return ResultStatus::Hold,
        Registration::Unknown => return ResultStatus::Unknown,
    }

    let Some(account) = owner.account(attempt) else {
        return ResultStatus::Hold;
    };
    if !account.plan.allows(attempt)
        || !valid_reference(account.evidence_ref)
        || !owner.current(attempt)
    {
        return ResultStatus::Hold;
    }

    let reference = account.evidence_ref.as_bytes();
    let prefix_len = 2 + reference.len();
    let Some(key) = owner.capture_key(attempt) else {
        return ResultStatus::Hold;
    };
    if key.is_empty() || key.len() > MAX_BODY_LEN - prefix_len {
        return ResultStatus::Hold;
    }
    let mut body = Vec::with_capacity(prefix_len + key.len());
    body.extend_from_slice(&(reference.len() as u16).to_be_bytes());
    body.extend_from_slice(reference);
    body.extend_from_slice(&key);
    match Request::PUBLISH.exchange(owner, attempt, &body) {
        Terminal::KeyPublished => ResultStatus::KeyPublished,
        Terminal::Hold => ResultStatus::Hold,
        _ => ResultStatus::Unknown,
    }
}
