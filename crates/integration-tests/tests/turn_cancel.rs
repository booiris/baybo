use std::sync::Arc;
use std::time::Duration;

use baybo_cli::cli::TurnCmd;
use baybo_cli::{Commands, ContextBuilder, Invocation, dispatch};
use baybo_config::BayboConfig;
use baybo_gateway::AdminToken;
use baybo_gateway::server::build_admin_router_for_tests;
use baybo_gateway::test_support::build_test_deps;
use baybo_model::{SessionId, TriggerKind, TurnId};
use baybo_turn::{
    CancelReason, ContentInput, TurnIdle, TurnInput, TurnLifecycle, TurnOutput, TurnPhase,
    TurnSpec, TurnStatus,
};
use tokio::net::{TcpListener, TcpSocket};
use tokio_util::sync::CancellationToken;

fn command(id: TurnId, yes: bool) -> Commands {
    Commands::Turn {
        cmd: TurnCmd::Cancel {
            id: id.to_string(),
            yes,
        },
    }
}

fn spec() -> TurnSpec {
    TurnSpec {
        session_id: SessionId::new(),
        origin: TriggerKind::User,
        input: TurnInput::UserChat(ContentInput { content: vec![] }),
        parent_turn_id: None,
    }
}

#[tokio::test]
async fn argv_cancel_reaches_gateway_owner_even_after_foreign_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut gateway = build_test_deps(address).await;
    let deps = &mut gateway.deps;
    let _lock = baybo_workspace::acquire_workspace_lock(deps.workspace_paths.root()).unwrap();
    deps.admin_token = AdminToken::new(deps.secret_vault.clone())
        .mint_if_absent()
        .await
        .unwrap();
    let router = build_admin_router_for_tests(deps);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = BayboConfig::default();
    config.gateway.port = address.port();
    let cli = Arc::new(TurnLifecycle::new(deps.stores.turn.clone()));
    let ctx = ContextBuilder::new(Arc::new(config))
        .workspace(deps.workspace_paths.clone())
        .secret_vault(deps.secret_vault.clone())
        .turn(cli.clone())
        .build()
        .with_invocation(Invocation::Argv);
    let owner = &deps.turn_lifecycle;
    for foreign in [false, true] {
        let token = CancellationToken::new();
        let (id, guard) = owner.begin_fresh(spec(), &token).await.unwrap();
        let mut events = owner.subscribe_lifecycle_events();
        if foreign {
            cli.cancel(&id, CancelReason::UserStopped, vec![])
                .await
                .unwrap();
            assert!(!token.is_cancelled());
        }
        for _ in 0..2 {
            let result = dispatch::run(&ctx, command(id, false)).await.unwrap();
            assert_eq!(result.data.unwrap()["status"], "cancelled");
            assert!(token.is_cancelled());
        }
        if !foreign {
            assert_eq!(events.try_recv().unwrap().phase, TurnPhase::Cancelled);
        }
        assert!(events.is_empty());
        assert_eq!(
            owner.wait_until_idle(&id, Duration::ZERO).await.unwrap(),
            TurnIdle::TimedOut
        );
        drop(guard);
        assert_eq!(
            owner
                .wait_until_idle(&id, Duration::from_secs(1))
                .await
                .unwrap(),
            TurnIdle::Exited
        );
    }
    let missing = dispatch::run(&ctx, command(TurnId::new(), false))
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("404"));

    let token = CancellationToken::new();
    let (id, _guard) = owner.begin_fresh(spec(), &token).await.unwrap();
    owner
        .complete(
            &id,
            TurnOutput::Structured {
                value: serde_json::json!(42),
            },
        )
        .await
        .unwrap();
    let out = dispatch::run(&ctx, command(id, false)).await.unwrap();
    assert_eq!(out.data.unwrap()["status"], "completed");
    assert!(!token.is_cancelled());

    AdminToken::new(deps.secret_vault.clone())
        .rotate()
        .await
        .unwrap();
    let token = CancellationToken::new();
    let (id, _other) = owner.begin_fresh(spec(), &token).await.unwrap();
    let refused = dispatch::run(&ctx, command(id, false)).await.unwrap_err();
    assert!(refused.to_string().contains("refused"));
    assert!(!token.is_cancelled());
    assert!(matches!(
        owner.get(&id).await.unwrap().unwrap().status,
        TurnStatus::InProgress
    ));
    server.abort();
}

#[tokio::test]
async fn unavailable_gateway_never_falls_back_to_sqlite_and_offline_cancel_holds_lock() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    let gateway = build_test_deps(address).await;
    let deps = &gateway.deps;
    let lock = baybo_workspace::acquire_workspace_lock(deps.workspace_paths.root()).unwrap();
    AdminToken::new(deps.secret_vault.clone())
        .mint_if_absent()
        .await
        .unwrap();
    let mut config = BayboConfig::default();
    config.gateway.port = address.port();
    let ctx = ContextBuilder::new(Arc::new(config))
        .workspace(deps.workspace_paths.clone())
        .secret_vault(deps.secret_vault.clone())
        .turn(Arc::new(TurnLifecycle::new(deps.stores.turn.clone())))
        .build()
        .with_invocation(Invocation::Argv);
    let owner = &deps.turn_lifecycle;
    let token = CancellationToken::new();
    let (id, guard) = owner.begin_fresh(spec(), &token).await.unwrap();
    assert!(dispatch::run(&ctx, command(id, false)).await.is_err());
    assert!(!token.is_cancelled());
    assert!(matches!(
        owner.get(&id).await.unwrap().unwrap().status,
        TurnStatus::InProgress
    ));
    drop(guard);
    drop(lock);
    let out = dispatch::run(&ctx, command(id, false)).await.unwrap();
    assert_eq!(out.data.unwrap()["status"], "cancelled");
    assert!(matches!(
        owner.get(&id).await.unwrap().unwrap().status,
        TurnStatus::Cancelled(_)
    ));
}

#[tokio::test]
async fn slash_cancel_requires_confirmation_and_signals_the_shared_owner() {
    let gateway = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
    let deps = &gateway.deps;
    let _lock = baybo_workspace::acquire_workspace_lock(deps.workspace_paths.root()).unwrap();
    let ctx = ContextBuilder::new(deps.config.clone())
        .workspace(deps.workspace_paths.clone())
        .turn(deps.turn_lifecycle.clone())
        .build()
        .with_invocation(Invocation::Slash);
    let token = CancellationToken::new();
    let (id, _guard) = deps
        .turn_lifecycle
        .begin_fresh(spec(), &token)
        .await
        .unwrap();
    assert!(dispatch::run(&ctx, command(id, false)).await.is_err());
    assert!(!token.is_cancelled());
    dispatch::run(&ctx, command(id, true)).await.unwrap();
    assert!(token.is_cancelled());
}
