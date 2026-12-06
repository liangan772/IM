//! WS 连接处理。
//!
//! 一个连接被拆成两个任务：写侧只从队列取数据往 socket 塞，读侧只解析
//! 客户端发来的帧。**永远不要在写侧做业务逻辑**——写侧的每一次 `.await`
//! 都可能被一个慢客户端拖住，而它占着的是 tokio 的调度线程。
//!
//! 协议：
//!
//! ```text
//! 客户端 → 服务端
//!   {"op":"sub","channel_id":"uuid"}
//!   {"op":"unsub","channel_id":"uuid"}
//!   {"op":"ping"}
//!
//! 服务端 → 客户端
//!   {"type":"hello","user_id":"uuid","conn_id":"uuid"}
//!   {"type":"message.created","channel_id":"uuid","seq":N,"message":{...}}
//!   {"type":"message.updated","channel_id":"uuid","seq":N,"message":{...}}
//!   {"type":"message.deleted","channel_id":"uuid","seq":N,"message_id":N}
//!   {"type":"channel.read","channel_id":"uuid","user_id":"uuid","seq":N}
//!   {"type":"channel.revoked","channel_id":"uuid"}
//!   {"type":"subscribed","channel_id":"uuid"}
//!   {"type":"error","code":"...","detail":"..."}
//!   {"type":"ping"} / {"type":"pong"}
//! ```
//!
//! # 帧类型为什么用 `message.created` 而不是统一 `message`
//!
//! 编辑和下架如果都发成 `message`，客户端无法判断该「合并进列表」还是
//! 「从列表移除」，只能一律当成新消息——结果是编辑变成重复消息，下架
//! 完全看不见。类型前缀直接把意图写在帧上，客户端按 `type` 分派即可。
//!
//! # 下行不保证顺序、不保证到达
//!
//! 广播链路是 at-least-once，且节点间可能乱序。客户端必须按 `seq` 排序
//! 去重，并在重连后按本地最大 `seq` 拉一次历史补齐。这一点没有例外。

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use im_core::perm::Permissions;
use im_db::{repo, Db};
use im_shared::Config;

use crate::hub::{self, Conn, Hub, Payload};

#[derive(Clone)]
pub struct GwState {
    pub cfg: Config,
    pub db: Db,
    pub hub: Arc<Hub>,
}

pub fn router(state: GwState) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route("/healthz", get(|| async { "ok" }))
        .route("/stats", get(stats))
        .with_state(state)
}

async fn stats(State(st): State<GwState>) -> impl IntoResponse {
    let s = st.hub.stats().await;
    axum::Json(json!({
        "connections": s.conns,
        "users": s.users,
        "local_channels": s.channels,
        "subscribed_topics": st.hub.subscribed_channels().await,
        "dropped": s.dropped,
        "shards": st.cfg.shards,
    }))
}

#[derive(Deserialize)]
pub struct WsQuery {
    /// access token。用 query 而不是头：浏览器的 WebSocket API 无法设置
    /// 自定义请求头。代价是 token 会进访问日志，所以 access 的 TTL 必须短。
    pub token: Option<String>,
}

async fn ws_handler(
    State(st): State<GwState>,
    ws: WebSocketUpgrade,
    Query(q): Query<WsQuery>,
    headers: HeaderMap,
) -> Response {
    // 优先用 Authorization 头（原生客户端可以设），回退到 query
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
        .or(q.token);

    let Some(token) = token else {
        return (StatusCode::UNAUTHORIZED, "缺少 token").into_response();
    };

    let user_id = match im_shared::token::verify_access(&st.cfg.jwt_secret, &token) {
        Ok((uid, _sid)) => uid,
        Err(_) => return (StatusCode::UNAUTHORIZED, "token 无效或已过期").into_response(),
    };

    ws.on_upgrade(move |socket| handle_socket(st, socket, user_id))
}

async fn handle_socket(st: GwState, socket: WebSocket, user_id: Uuid) {
    let conn_id = Uuid::now_v7();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Payload>(hub::conn_queue_size());

    if let Err(reason) = st
        .hub
        .register(Conn {
            id: conn_id,
            user_id,
            tx: tx.clone(),
            channels: Default::default(),
        })
        .await
    {
        let _ = tx
            .send(Arc::new(
                json!({"type":"error","code":"too_many_connections","detail":reason})
                    .to_string()
                    .into_bytes(),
            ))
            .await;
        return;
    }

    let (sink, mut stream) = socket.split();

    // 写侧：只做「队列 → socket」。
    let writer = tokio::spawn(async move {
        write_loop(sink, &mut rx).await;
    });

    try_send(
        &tx,
        json!({"type":"hello","user_id":user_id,"conn_id":conn_id}),
    );

    // 读侧：解析客户端指令。空闲超时用来清理「TCP 还连着但客户端已死」。
    loop {
        let frame = match tokio::time::timeout(hub::IDLE_TIMEOUT, stream.next()).await {
            Err(_) => {
                tracing::debug!(%user_id, "连接空闲超时");
                break;
            }
            Ok(None) => break,
            Ok(Some(Err(_))) => break,
            Ok(Some(Ok(m))) => m,
        };

        match frame {
            Message::Text(text) => {
                if !handle_client_text(&st, user_id, conn_id, &tx, text.as_str()).await {
                    break;
                }
            }
            Message::Binary(_) => {
                // 协议只收 JSON 文本；二进制帧直接忽略，不报错
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    st.hub.unregister(user_id, conn_id).await;
    writer.abort();
    tracing::debug!(%user_id, %conn_id, "连接已关闭");
}

async fn write_loop(
    mut sink: SplitSink<WebSocket, Message>,
    rx: &mut tokio::sync::mpsc::Receiver<Payload>,
) {
    let mut ticker = tokio::time::interval(hub::HEARTBEAT);
    loop {
        tokio::select! {
            biased;
            maybe = rx.recv() => {
                match maybe {
                    Some(payload) => {
                        let text = String::from_utf8_lossy(&payload).to_string();
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = ticker.tick() => {
                if sink.send(Message::Text("{\"type\":\"ping\"}".into())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = sink.close().await;
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ClientMsg {
    Sub { channel_id: Uuid },
    Unsub { channel_id: Uuid },
    Ping,
}

/// 返回 false 表示应当关闭连接。
async fn handle_client_text(
    st: &GwState,
    user_id: Uuid,
    conn_id: Uuid,
    tx: &tokio::sync::mpsc::Sender<Payload>,
    text: &str,
) -> bool {
    let msg: ClientMsg = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(e) => {
            try_send(
                tx,
                json!({"type":"error","code":"bad_frame","detail":e.to_string()}),
            );
            return true; // 协议错误不致命，继续听
        }
    };

    match msg {
        ClientMsg::Ping => {
            try_send(tx, json!({"type":"pong"}));
        }
        ClientMsg::Sub { channel_id } => {
            match repo::channels::permissions_for(st.db.pool(), channel_id, user_id).await {
                Ok(p) if p.contains(Permissions::VIEW_CHANNEL) => {
                    st.hub.subscribe_channel(user_id, conn_id, channel_id).await;
                    try_send(tx, json!({"type":"subscribed","channel_id":channel_id}));
                }
                Ok(_) => {
                    try_send(
                        tx,
                        json!({"type":"error","code":"forbidden","detail":"无权查看该频道"}),
                    );
                }
                Err(_) => {
                    try_send(
                        tx,
                        json!({"type":"error","code":"not_found","detail":"频道不存在"}),
                    );
                }
            }
        }
        ClientMsg::Unsub { channel_id } => {
            st.hub
                .unsubscribe_channel(user_id, conn_id, channel_id)
                .await;
        }
    }
    true
}

fn try_send(tx: &tokio::sync::mpsc::Sender<Payload>, v: serde_json::Value) {
    // 队列满说明客户端读不动了，这一帧丢掉即可——它只是控制帧，
    // 真正的消息有 seq，客户端重连后会补。
    let _ = tx.try_send(Arc::new(v.to_string().into_bytes()));
}
