//! Multi-seat dependency completion on the actual coordinator.
use super::*;
#[tokio::test]
async fn multi_seat_dependencies_complete_only_after_host_releases_verified_seat() {
    use std::sync::Arc;
    use tinyhivemind_hives::{
        AgentRegistration, Coordinator, CoordinatorOptions, Destination, EpisodePhase, HiveInfo,
        MemoryStorage, SendMessage,
    };
    let c = Arc::new(
        Coordinator::new(
            "runtime".into(),
            Arc::new(MemoryStorage::new()),
            CoordinatorOptions {
                round_width: 2,
                ..CoordinatorOptions::default()
            },
        )
        .await
        .unwrap(),
    );
    let make = |id: &str, seat: &str, deps: Vec<String>| crate::BlueprintNode {
        id: id.into(),
        statement: "answer".into(),
        owner_role: seat.into(),
        dependencies: deps,
        verifier: crate::Verifier {
            kind: crate::VerifierKind::HeldOutReference,
            spec: "golden".into(),
        },
        status: crate::NodeStatus::Open,
    };
    let blueprint = crate::Blueprint::new(vec![
        make("first", "seat", vec![]),
        make("second", "other", vec!["first".into()]),
    ])
    .unwrap();
    let registry = two_seat_registry();
    let runner = Arc::new(
        VerifiedRunner::new(
            &c,
            Arc::new(Producer {
                content: b"yes".to_vec(),
                forge: false,
            }),
            Arc::new(registry),
            blueprint,
        )
        .unwrap(),
    );
    for seat in ["seat", "other"] {
        c.register_agent(AgentRegistration {
            agent_id: seat.into(),
            runtime_id: "runtime".into(),
            runner: runner.clone(),
        })
        .await
        .unwrap();
    }
    c.create_hive(HiveInfo {
        hive_id: "h".into(),
        name: "h".into(),
        description: None,
        members: vec!["seat".into(), "other".into()],
    })
    .await
    .unwrap();
    c.send_as_host(SendMessage {
        message_id: "m".into(),
        sender: "ignored".into(),
        destination: Destination::Hive("h".into()),
        body: "task".into(),
        thread: None,
        only_for: vec![],
        starters: vec!["seat".into(), "other".into()],
    })
    .await
    .unwrap();
    c.run_until_idle().await.unwrap();
    c.release("other").await.unwrap();
    c.run_until_idle().await.unwrap();
    assert_eq!(runner.evidence().unwrap().len(), 2);
    assert_eq!(
        c.episodes().unwrap()[0].phase,
        EpisodePhase::AwaitingRelease
    );
    c.release("seat").await.unwrap();
    c.run_until_idle().await.unwrap();
    assert_eq!(c.episodes().unwrap()[0].phase, EpisodePhase::Settled);
}

fn two_seat_registry() -> VerifierRegistry {
    VerifierRegistry::new(vec![
        VerifierDeclaration {
            node_id: "first".into(),
            owner_seat: "seat".into(),
            verifier: HostVerifier::Golden {
                expected: b"yes".to_vec(),
            },
        },
        VerifierDeclaration {
            node_id: "second".into(),
            owner_seat: "other".into(),
            verifier: HostVerifier::Golden {
                expected: b"yes".to_vec(),
            },
        },
    ])
    .unwrap()
}

/// A producer that never yields an artifact.
struct Refuse;
impl ArtifactProducer for Refuse {
    fn produce(
        &self,
        _request: tinyhivemind_hives::TurnRequest,
        _binding: VerificationBinding,
    ) -> ArtifactFuture {
        Box::pin(async { Err(crate::Error::HostFailed) })
    }
}

/// One node, `node`, owned by `seat`, as [`registry`] declares it.
fn one_node() -> crate::Blueprint {
    crate::Blueprint::new(vec![crate::BlueprintNode {
        id: "node".into(),
        statement: "exact answer".into(),
        owner_role: "seat".into(),
        dependencies: vec![],
        verifier: crate::Verifier {
            kind: crate::VerifierKind::Execution,
            spec: "private".into(),
        },
        status: crate::NodeStatus::Open,
    }])
    .unwrap()
}

/// A turn for `seat`, on `episode` when given.
fn turn(episode: Option<&str>) -> tinyhivemind_hives::TurnRequest {
    tinyhivemind_hives::TurnRequest {
        turn_id: "t".into(),
        scheduled_job_id: None,
        teammates: vec![],
        agent_id: "seat".into(),
        session_id: None,
        messages: vec![],
        memberships: vec![],
        episode: episode.map(|id| tinyhivemind_hives::EpisodeContext {
            episode_id: id.into(),
            hive_id: "h".into(),
            thread: None,
            brief: String::new(),
        }),
        resumption: None,
    }
}

#[tokio::test]
async fn a_runner_refuses_a_mismatched_blueprint_and_parks_turns_it_cannot_bind() {
    use std::sync::Arc;
    use tinyhivemind_hives::{
        AgentRunner, Coordinator, CoordinatorOptions, MemoryStorage, TurnDisposition,
    };
    let c = Arc::new(
        Coordinator::new(
            "runtime".into(),
            Arc::new(MemoryStorage::new()),
            CoordinatorOptions::default(),
        )
        .await
        .unwrap(),
    );
    // A registry declaring other nodes than the blueprint is refused.
    let mismatched = VerifiedRunner::new(
        &c,
        Arc::new(Refuse),
        Arc::new(two_seat_registry()),
        one_node(),
    );
    assert!(matches!(mismatched, Err(crate::Error::InvalidBlueprint)));
    let golden = HostVerifier::Golden {
        expected: b"yes".to_vec(),
    };
    let runner =
        VerifiedRunner::new(&c, Arc::new(Refuse), Arc::new(registry(golden)), one_node()).unwrap();
    assert!(format!("{runner:?}").starts_with("VerifiedRunner"));
    // A direct message, with no episode, and an episode the coordinator
    // never opened are both parked without verifying anything.
    for episode in [None, Some("unknown")] {
        let outcome = runner.run(turn(episode)).await.unwrap();
        assert_eq!(outcome.disposition, TurnDisposition::Parked);
        assert_eq!(outcome.session_id, "verified:seat");
    }
    assert_eq!(
        runner.evidence().unwrap(),
        Vec::<VerificationEvidence>::new()
    );
}

#[tokio::test]
async fn a_producer_that_yields_no_artifact_parks_the_episode_unverified() {
    use std::sync::Arc;
    use tinyhivemind_hives::{
        AgentRegistration, Coordinator, CoordinatorOptions, Destination, EpisodePhase, HiveInfo,
        MemoryStorage, SendMessage,
    };
    let c = Arc::new(
        Coordinator::new(
            "runtime".into(),
            Arc::new(MemoryStorage::new()),
            CoordinatorOptions::default(),
        )
        .await
        .unwrap(),
    );
    let golden = HostVerifier::Golden {
        expected: b"yes".to_vec(),
    };
    let runner = Arc::new(
        VerifiedRunner::new(&c, Arc::new(Refuse), Arc::new(registry(golden)), one_node()).unwrap(),
    );
    c.register_agent(AgentRegistration {
        agent_id: "seat".into(),
        runtime_id: "runtime".into(),
        runner: runner.clone(),
    })
    .await
    .unwrap();
    c.create_hive(HiveInfo {
        hive_id: "h".into(),
        name: "h".into(),
        description: None,
        members: vec!["seat".into()],
    })
    .await
    .unwrap();
    c.send_as_host(SendMessage {
        message_id: "m".into(),
        sender: "ignored".into(),
        destination: Destination::Hive("h".into()),
        body: "task".into(),
        thread: None,
        only_for: vec![],
        starters: vec![],
    })
    .await
    .unwrap();
    c.run_until_idle().await.unwrap();
    assert_eq!(
        c.episodes().unwrap()[0].phase,
        EpisodePhase::AwaitingRelease
    );
    assert_eq!(
        runner.evidence().unwrap(),
        Vec::<VerificationEvidence>::new()
    );
}
