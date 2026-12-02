use super::*;
use sha2::{Digest, Sha256};

const STAGED: &str = "0000005f4d53423180010100000000000000010000000000000001000000000000000139d0bb53f1691608fb9ec6a8efe8769754be2bc7172ba694232bae2fdb8d7d20000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const PUBLISHED: &str = "0000005f4d53423180020200000000000000020000000000000002000000000000000239d0bb53f1691608fb9ec6a8efe8769754be2bc7172ba694232bae2fdb8d7d20000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const READBACK: &str = "0000005f4d53423180020200000000000000030000000000000003000000000000000239d0bb53f1691608fb9ec6a8efe8769754be2bc7172ba694232bae2fdb8d7d20000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const UNKNOWN_KEY: &str = "0000005f4d53423180020400000000000000020000000000000002000000000000000239d0bb53f1691608fb9ec6a8efe8769754be2bc7172ba694232bae2fdb8d7d20000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const WRONG_PHASE: &str = "0000005f4d53423180010200000000000000020000000000000002000000000000000239d0bb53f1691608fb9ec6a8efe8769754be2bc7172ba694232bae2fdb8d7d20000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

const PASSWORD: &[u8] = b"SYNTHETIC-PASSWORD";
const PRICE_SHA256: &str = "446b438ff5b7e5023d430dd0661dcec21e9af057249522ff0326dc812db42036";

fn fixture() -> Attempt<'static> {
    Attempt {
        attempt: "synthetic-attempt-485",
        origin: "https://massive.com",
        profile: "synthetic-profile",
        target: "synthetic-target",
        generation: "0101010101010101010101010101010101010101010101010101010101010101",
        deadline: "synthetic-original-deadline",
        peer_binding: std::array::from_fn(|i| i as u8),
    }
}

#[derive(Clone, Copy, Debug)]
enum PreSubmitPrice {
    Current,
    Missing,
    Stale,
    OtherAttempt,
    InvalidDigest,
    Paid,
}

struct Fake {
    admitted: bool,
    claimed: bool,
    exchanges: Vec<String>,
    submits: usize,
    submitted_price_sha256: Option<String>,
    verifications: usize,
    captures: usize,
    offer_verified: bool,
    pre_submit_price: PreSubmitPrice,
    offer_observations: Vec<usize>,
    account_attempt: Attempt<'static>,
    account_name: &'static str,
    submit_result: Registration,
    first_reply: Option<&'static str>,
    second_reply: Option<&'static str>,
    expires_after: Option<usize>,
    claim_unknown: bool,
}

impl Fake {
    fn healthy() -> Self {
        Self {
            admitted: true,
            claimed: false,
            exchanges: Vec::new(),
            submits: 0,
            submitted_price_sha256: None,
            verifications: 0,
            captures: 0,
            offer_verified: true,
            pre_submit_price: PreSubmitPrice::Current,
            offer_observations: Vec::new(),
            account_attempt: fixture(),
            account_name: "Stocks Basic",
            submit_result: Registration::Registered,
            first_reply: Some(STAGED),
            second_reply: Some(PUBLISHED),
            expires_after: None,
            claim_unknown: false,
        }
    }
}

fn plan(attempt: Attempt<'static>, name: &'static str) -> Plan<'static> {
    Plan {
        attempt,
        name,
        currency: "USD",
        cents: 0,
        no_payment: true,
        no_conversion: true,
        challenges_clear: true,
    }
}

impl Owner<'static> for Fake {
    fn current(&mut self, attempt: &Attempt<'static>) -> bool {
        self.admitted && attempt == &fixture() && self.expires_after != Some(self.exchanges.len())
    }

    fn offer(&mut self, attempt: &Attempt<'static>) -> Option<Offer<'static>> {
        self.offer_observations.push(self.exchanges.len());
        Some(Offer {
            url: "https://massive.com/pricing?product=stocks",
            policies_verified: self.offer_verified,
            plan: plan(*attempt, "Stocks Basic"),
        })
    }

    fn claim(&mut self, _: &Attempt<'static>) -> Claim {
        if self.claim_unknown {
            return Claim::Unknown;
        }
        if std::mem::replace(&mut self.claimed, true) {
            return Claim::Refused;
        }
        Claim::New
    }

    fn exchange(&mut self, _: &Attempt<'static>, request: &[u8]) -> Option<Vec<u8>> {
        self.exchanges.push(hex::encode(Sha256::digest(request)));
        match self.exchanges.len() {
            1 => self.first_reply.map(|reply| hex::decode(reply).unwrap()),
            2 => self.second_reply.map(|reply| hex::decode(reply).unwrap()),
            _ => panic!("unexpected request"),
        }
    }

    fn capture_pre_submit_offer(
        &mut self,
        attempt: &Attempt<'static>,
    ) -> Option<PreSubmitOffer<'static>> {
        let offer = self.offer(attempt)?;
        let mut capture = PreSubmitOffer {
            offer,
            evidence_sha256: PRICE_SHA256,
            current_pre_submit_capture_verified: true,
        };
        match self.pre_submit_price {
            PreSubmitPrice::Current => {}
            PreSubmitPrice::Missing => return None,
            PreSubmitPrice::Stale => capture.current_pre_submit_capture_verified = false,
            PreSubmitPrice::OtherAttempt => {
                capture.offer.plan.attempt.attempt = "different-attempt"
            }
            PreSubmitPrice::InvalidDigest => capture.evidence_sha256 = "not-a-recorded-digest",
            PreSubmitPrice::Paid => capture.offer.plan.cents = 99,
        }
        Some(capture)
    }

    fn submit(
        &mut self,
        _: &Attempt<'static>,
        password: &[u8],
        price_evidence_sha256: &str,
    ) -> Registration {
        assert_eq!(password, PASSWORD);
        self.submitted_price_sha256 = Some(price_evidence_sha256.to_owned());
        self.submits += 1;
        self.submit_result
    }

    fn use_verification_file(&mut self, _: &Attempt<'static>) -> Registration {
        self.verifications += 1;
        Registration::Registered
    }

    fn account(&mut self, _: &Attempt<'static>) -> Option<Account<'static>> {
        Some(Account {
            evidence_ref: "synthetic-account-proof",
            plan: plan(self.account_attempt, self.account_name),
        })
    }

    fn capture_key(&mut self, _: &Attempt<'static>) -> Option<Vec<u8>> {
        self.captures += 1;
        Some(b"SYNTHETIC-KEY".to_vec())
    }
}

#[test]
fn original_attempt_publishes_only_after_the_frozen_durable_terminals() {
    let mut owner = Fake::healthy();
    assert_eq!(
        run(&mut owner, &fixture(), PASSWORD),
        ResultStatus::KeyPublished
    );
    assert_eq!(
        owner.exchanges,
        [
            "783158e52eab23ca851d62194b80c477ee88608e8c05dce3a038d9b886c29727",
            "bc8f4222aefe716356c46e80a451beb08a98a8ed17d73d44d306ce1257c6b7ba",
        ]
    );
    assert_eq!(
        (owner.submits, owner.verifications, owner.captures),
        (1, 0, 1)
    );
}

#[test]
fn read_terminal_vector_targets_only_the_original_key_sequence() {
    let attempt = fixture();
    let read = Request {
        kind: 3,
        phase: Phase::Key,
        sequence: 3,
        effect_sequence: 2,
    };
    let frame = read.encode(&attempt, &[]);
    assert_eq!(
        hex::encode(Sha256::digest(frame)),
        "266df43a1c99e9f28160a707b5d3a33f50f2dc3bf3f685aa3d884a8a5728c226",
    );
    assert_eq!(
        read.decode_terminal(&attempt, &hex::decode(READBACK).unwrap()),
        Some(Terminal::KeyPublished),
    );
    assert_eq!(
        read.decode_terminal(&attempt, &hex::decode(PUBLISHED).unwrap()),
        None
    );
}

#[test]
fn invalid_or_unowned_attempts_and_unverified_offer_cannot_stage_password() {
    for (attempt, admitted, offer_verified) in [
        (
            Attempt {
                origin: "https://invalid.example",
                ..fixture()
            },
            true,
            true,
        ),
        (
            Attempt {
                generation: "stale-generation",
                ..fixture()
            },
            true,
            true,
        ),
        (fixture(), false, true),
        (fixture(), true, false),
    ] {
        let mut owner = Fake {
            admitted,
            offer_verified,
            ..Fake::healthy()
        };
        assert_eq!(run(&mut owner, &attempt, PASSWORD), ResultStatus::Hold);
        assert!(!owner.claimed);
        assert!(owner.exchanges.is_empty());
        assert_eq!(owner.submits, 0);
    }
}

#[test]
fn missing_stage_terminal_never_reaches_submit_and_never_replays_the_write() {
    let mut owner = Fake {
        first_reply: None,
        ..Fake::healthy()
    };
    assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Unknown);
    assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Hold);
    assert_eq!(
        (owner.exchanges.len(), owner.submits, owner.captures),
        (1, 0, 0)
    );
}

#[test]
fn uncertain_original_claim_cannot_start_an_effect() {
    let mut owner = Fake {
        claim_unknown: true,
        ..Fake::healthy()
    };
    assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Unknown);
    assert!(owner.exchanges.is_empty());
    assert_eq!(owner.submits, 0);
}

#[test]
fn verification_is_used_once_only_if_the_original_signup_requested_it() {
    let mut owner = Fake {
        submit_result: Registration::VerificationRequired,
        ..Fake::healthy()
    };
    assert_eq!(
        run(&mut owner, &fixture(), PASSWORD),
        ResultStatus::KeyPublished
    );
    assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Hold);
    assert_eq!(
        (owner.submits, owner.verifications, owner.captures),
        (1, 1, 1)
    );
}

#[test]
fn refused_or_unknown_signup_does_not_use_verification_or_capture_key() {
    for (submit_result, expected) in [
        (Registration::Refused, ResultStatus::Hold),
        (Registration::Unknown, ResultStatus::Unknown),
    ] {
        let mut owner = Fake {
            submit_result,
            ..Fake::healthy()
        };
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), expected);
        assert_eq!(
            (
                owner.exchanges.len(),
                owner.submits,
                owner.verifications,
                owner.captures
            ),
            (1, 1, 0, 0)
        );
    }
}

#[test]
fn wrong_account_plan_or_wrong_original_generation_refuses_before_key_capture() {
    for (account_attempt, account_name) in [
        (fixture(), "Stocks Advanced"),
        (
            Attempt {
                generation: "f101010101010101010101010101010101010101010101010101010101010101",
                ..fixture()
            },
            "Stocks Basic",
        ),
    ] {
        let mut owner = Fake {
            account_attempt,
            account_name,
            ..Fake::healthy()
        };
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Hold);
        assert_eq!(
            (owner.exchanges.len(), owner.submits, owner.captures),
            (1, 1, 0)
        );
    }
}

#[test]
fn malformed_or_unknown_key_terminal_never_reports_success_or_enables_replay() {
    for rejected in [None, Some(UNKNOWN_KEY), Some(WRONG_PHASE)] {
        let mut owner = Fake {
            second_reply: rejected,
            ..Fake::healthy()
        };
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Unknown);
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Hold);
        assert_eq!((owner.exchanges.len(), owner.captures), (2, 1));
    }
}

#[test]
fn late_terminal_cannot_advance_stage_or_report_key_success() {
    for (count, expected_submits) in [(1, 0), (2, 1)] {
        let mut owner = Fake {
            expires_after: Some(count),
            ..Fake::healthy()
        };
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Unknown);
        assert_eq!(
            (owner.exchanges.len(), owner.submits),
            (count, expected_submits)
        );
    }
}

#[test]
fn terminal_rejects_wrong_framing_direction_correlation_context_and_peer() {
    let terminal = hex::decode(PUBLISHED).unwrap();
    let attempt = fixture();
    assert_eq!(
        Request::PUBLISH.decode_terminal(&attempt, &terminal),
        Some(Terminal::KeyPublished),
    );

    for index in [3, 4, 8, 9, 18, 26, 34, 35, 67] {
        let mut malformed = terminal.clone();
        malformed[index] ^= 1;
        assert_eq!(Request::PUBLISH.decode_terminal(&attempt, &malformed), None);
    }
    let mut nonempty = terminal;
    nonempty.push(0);
    assert_eq!(Request::PUBLISH.decode_terminal(&attempt, &nonempty), None);
}

#[test]
fn fresh_price_is_observed_again_after_confirmed_staging_before_submit() {
    let mut owner = Fake::healthy();
    assert_eq!(
        run(&mut owner, &fixture(), PASSWORD),
        ResultStatus::KeyPublished
    );
    assert_eq!(owner.offer_observations, [0, 1]);
    assert_eq!(owner.submits, 1);
    assert_eq!(owner.submitted_price_sha256.as_deref(), Some(PRICE_SHA256));
}

#[test]
fn unqualified_post_stage_price_stops_signup_and_preserves_original_claim() {
    for pre_submit_price in [
        PreSubmitPrice::Missing,
        PreSubmitPrice::Stale,
        PreSubmitPrice::OtherAttempt,
        PreSubmitPrice::InvalidDigest,
        PreSubmitPrice::Paid,
    ] {
        let mut owner = Fake {
            pre_submit_price,
            ..Fake::healthy()
        };
        assert_eq!(
            run(&mut owner, &fixture(), PASSWORD),
            ResultStatus::Hold,
            "{pre_submit_price:?}"
        );
        assert_eq!(run(&mut owner, &fixture(), PASSWORD), ResultStatus::Hold);
        assert_eq!(
            (owner.exchanges.len(), owner.submits, owner.captures),
            (1, 0, 0)
        );
    }
}
