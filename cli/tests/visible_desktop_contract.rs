//! Synthetic contract for the owned #1177 desktop handoff.
//! All identities, times and launcher outcomes are fixture inputs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    request: u64,
    profile_id: &'static str,
    profile_inode: u64,
    lease_generation: u64,
    build: &'static str,
    desktop: Desktop,
    opened_at: u64,
    deadline: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Desktop {
    console_session: u32,
    compositor_instance: u64,
    display_endpoint: (u64, u64),
}

#[derive(Clone, Copy)]
struct DesktopProof {
    binding: Selection,
    observed_at: u64,
    expires_at: u64,
}

#[derive(Clone, Copy)]
struct Observation {
    desktop_proof: Option<DesktopProof>,
    current: Selection,
    profile_busy: bool,
    time: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Refused,
    Held(Option<Process>),
    Ready(Process, Selection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    start: u64,
}

#[derive(Clone, Copy)]
struct Presentation {
    process: Process,
    binding: Selection,
    time: u64,
}

#[derive(Clone, Copy, Default)]
struct LaunchObservation {
    process: Option<Process>,
    presented: Option<Presentation>,
    received_at: u64,
}

#[derive(Default)]
struct AttemptSlot {
    started: Option<(Selection, Option<Process>)>,
}

fn attempt(
    slot: &mut AttemptSlot,
    selected: Selection,
    observation: Observation,
    launch: impl FnOnce(Selection) -> LaunchObservation,
) -> Outcome {
    let Some(proof) = observation.desktop_proof else {
        return Outcome::Refused;
    };
    if slot.started.is_some()
        || proof.binding != selected
        || proof.observed_at < selected.opened_at
        || proof.observed_at > observation.time
        || observation.time >= proof.expires_at
        || observation.current != selected
        || observation.profile_busy
        || observation.time >= selected.deadline
    {
        return Outcome::Refused;
    }
    slot.started = Some((selected, None));
    let result = launch(selected);
    slot.started = Some((selected, result.process));
    if let (Some(process), Some(presentation)) = (result.process, result.presented) {
        if presentation.process == process
            && presentation.binding == selected
            && presentation.time >= observation.time
            && presentation.time <= result.received_at
            && result.received_at < selected.deadline
        {
            return Outcome::Ready(process, selected);
        }
    }
    Outcome::Held(result.process)
}

fn qualified() -> (Selection, Observation) {
    let selected = Selection {
        request: 1,
        profile_id: "fixture-owned",
        profile_inode: 100,
        lease_generation: 3,
        build: "fixture-build",
        desktop: Desktop {
            console_session: 11,
            compositor_instance: 21,
            display_endpoint: (31, 41),
        },
        opened_at: 30,
        deadline: 50,
    };
    let observation = Observation {
        desktop_proof: Some(DesktopProof {
            binding: selected,
            observed_at: 35,
            expires_at: 48,
        }),
        current: selected,
        profile_busy: false,
        time: 40,
    };
    (selected, observation)
}

#[test]
fn a_matching_endpoint_without_trusted_presentation_proof_never_launches() {
    let (selected, mut observation) = qualified();
    observation.desktop_proof = None;
    let mut launches = 0;
    let outcome = attempt(
        &mut AttemptSlot::default(),
        selected,
        observation,
        |binding| {
            assert_eq!(binding, selected);
            launches += 1;
            LaunchObservation::default()
        },
    );
    assert_eq!((outcome, launches), (Outcome::Refused, 0));
}

#[test]
fn a_stale_or_wrong_preflight_refuses_before_the_only_launch() {
    let (selected, qualified) = qualified();
    let mut wrong_profile = selected;
    wrong_profile.profile_inode = 101;
    let mut wrong_workspace = selected;
    wrong_workspace.desktop.console_session = 12;
    let mut wrong_endpoint = selected;
    wrong_endpoint.desktop.display_endpoint.1 = 42;
    let mut stale_compositor = selected;
    stale_compositor.desktop.compositor_instance = 22;
    let mut wrong_lease = selected;
    wrong_lease.lease_generation = 4;
    let mut wrong_build = selected;
    wrong_build.build = "a-different-build";
    let mut previous_request = selected;
    previous_request.request = 2;
    let refused = [
        (
            "wrong profile",
            Observation {
                current: wrong_profile,
                ..qualified
            },
        ),
        (
            "wrong console",
            Observation {
                current: wrong_workspace,
                ..qualified
            },
        ),
        (
            "wrong endpoint",
            Observation {
                current: wrong_endpoint,
                ..qualified
            },
        ),
        (
            "stale compositor",
            Observation {
                current: stale_compositor,
                ..qualified
            },
        ),
        (
            "wrong generation",
            Observation {
                current: wrong_lease,
                ..qualified
            },
        ),
        (
            "wrong build",
            Observation {
                current: wrong_build,
                ..qualified
            },
        ),
        (
            "reused proof",
            Observation {
                desktop_proof: Some(DesktopProof {
                    binding: previous_request,
                    ..qualified.desktop_proof.unwrap()
                }),
                ..qualified
            },
        ),
        (
            "busy profile",
            Observation {
                profile_busy: true,
                ..qualified
            },
        ),
        (
            "deadline with a still-valid proof",
            Observation {
                desktop_proof: Some(DesktopProof {
                    expires_at: selected.deadline + 1,
                    ..qualified.desktop_proof.unwrap()
                }),
                time: selected.deadline,
                ..qualified
            },
        ),
    ];
    for (case, observation) in refused {
        let mut launches = 0;
        let outcome = attempt(
            &mut AttemptSlot::default(),
            selected,
            observation,
            |binding| {
                assert_eq!(binding, selected);
                launches += 1;
                LaunchObservation::default()
            },
        );
        assert_eq!((outcome, launches), (Outcome::Refused, 0), "{case}");
    }
}

#[test]
fn a_launched_process_needs_matching_timely_presentation() {
    let (selected, observation) = qualified();
    let process = Process { pid: 20, start: 55 };
    let presented = Presentation {
        process,
        binding: selected,
        time: 45,
    };
    let mut wrong_process = presented;
    wrong_process.process.start = 56;
    let mut wrong_display = presented;
    wrong_display.binding.desktop.console_session = 12;
    let mut early = presented;
    early.time = observation.time - 1;
    let mut expired = presented;
    expired.time = selected.deadline;
    for (evidence, expected) in [
        (None, Outcome::Held(Some(process))),
        (Some(wrong_process), Outcome::Held(Some(process))),
        (Some(wrong_display), Outcome::Held(Some(process))),
        (Some(early), Outcome::Held(Some(process))),
        (Some(expired), Outcome::Held(Some(process))),
        (Some(presented), Outcome::Ready(process, selected)),
    ] {
        let mut launches = 0;
        let outcome = attempt(
            &mut AttemptSlot::default(),
            selected,
            observation,
            |binding| {
                assert_eq!(binding, selected);
                launches += 1;
                LaunchObservation {
                    process: Some(process),
                    presented: evidence,
                    received_at: 46,
                }
            },
        );
        assert_eq!((outcome, launches), (expected, 1));
    }
}

#[test]
fn same_binding_proof_must_be_fresh_at_dispatch() {
    let (selected, qualified) = qualified();
    let proof = qualified.desktop_proof.unwrap();
    for (observed_at, expires_at) in [(29, 48), (35, 40), (41, 48)] {
        let observation = Observation {
            desktop_proof: Some(DesktopProof {
                observed_at,
                expires_at,
                ..proof
            }),
            ..qualified
        };
        let mut slot = AttemptSlot::default();
        let result = attempt(&mut slot, selected, observation, |_| {
            panic!("stale or future proof must refuse before dispatch")
        });
        assert_eq!(result, Outcome::Refused);
        assert_eq!(slot.started, None);
    }
}

#[test]
fn matching_presentation_received_at_deadline_retains_custody() {
    let (selected, observation) = qualified();
    let process = Process { pid: 20, start: 55 };
    let mut slot = AttemptSlot::default();
    let outcome = attempt(&mut slot, selected, observation, |binding| {
        assert_eq!(binding, selected);
        LaunchObservation {
            process: Some(process),
            presented: Some(Presentation {
                process,
                binding,
                time: 45,
            }),
            received_at: selected.deadline,
        }
    });
    assert_eq!(outcome, Outcome::Held(Some(process)));
    assert_eq!(slot.started, Some((selected, Some(process))));
}

#[test]
fn uncertain_launch_retains_the_attempt_with_or_without_process_readback() {
    let (selected, observation) = qualified();
    let process = Process { pid: 20, start: 55 };
    let mut wrong_profile = selected;
    wrong_profile.profile_inode += 1;
    for (observed, presented) in [
        (None, None),
        (
            Some(process),
            Some(Presentation {
                process,
                binding: wrong_profile,
                time: 45,
            }),
        ),
    ] {
        let mut slot = AttemptSlot::default();
        let outcome = attempt(&mut slot, selected, observation, |binding| {
            assert_eq!(binding, selected);
            LaunchObservation {
                process: observed,
                presented,
                received_at: 46,
            }
        });
        assert_eq!(outcome, Outcome::Held(observed));
        assert_eq!(slot.started, Some((selected, observed)));
        assert_eq!(
            attempt(&mut slot, selected, observation, |_| panic!(
                "duplicate launch"
            )),
            Outcome::Refused
        );
        assert_eq!(slot.started, Some((selected, observed)));
    }
}
