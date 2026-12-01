use super::list_query::{self, TunnelMatchInput};
use super::proto;
use super::support::{
    auth_context, bandwidth_limit_text, bool_text, forbidden_response, player_online,
    record_operation, AuthContext,
};
use crate::global::manager::GLOBAL_MANAGER;
use crate::global::GLOBAL_DB_POOL;
use crate::orm_entity::prelude::User;
use crate::orm_entity::tunnel;
use crate::orm_entity::user;
use crate::utils::str::{is_valid_tunnel_endpoint_address, is_valid_tunnel_source_address};
use actix_identity::Identity;
use actix_web::{HttpResponse, Responder};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::collections::HashMap;

pub(super) async fn tunnel_list(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelListRequest>(&body)?;
    let query = match list_query::parse_tunnel_list_query(
        &req.q,
        req.tunnel_type,
        req.enabled,
        req.user_id,
        &req.user_role,
        &req.listen_status,
    ) {
        Ok(query) => query,
        Err(msg) => {
            return Ok(HttpResponse::Ok().json(proto::GeneralResponse { code: -1, msg }))
        }
    };

    if let Some(user_id) = query.user_id {
        if auth.role != "admin" && auth.user_id != Some(user_id) {
            return Ok(forbidden_response());
        }
    }

    let page_number = req.page_number;
    let page_size = list_query::normalize_page_size(req.page_size);

    // Single snapshot of the in-memory tunnel set for a consistent page.
    let snapshot: Vec<tunnel::Model> = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .cloned()
        .collect();

    let visible: Vec<tunnel::Model> = if auth.role == "admin" {
        snapshot
    } else if let Some(user_id) = auth.user_id {
        snapshot
            .into_iter()
            .filter(|data| data.sender == user_id || data.receiver == user_id)
            .collect()
    } else {
        Vec::new()
    };

    let user_ids: Vec<u32> = {
        let mut ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for data in &visible {
            if data.sender != 0 {
                ids.insert(data.sender);
            }
            if data.receiver != 0 {
                ids.insert(data.receiver);
            }
        }
        ids.into_iter().collect()
    };
    let user_name_map: HashMap<u32, String> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        User::find()
            .filter(user::Column::Id.is_in(user_ids))
            .all(GLOBAL_DB_POOL.get().unwrap())
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|u| (u.id, u.username))
            .collect()
    };

    let mut online_cache: HashMap<u32, bool> = HashMap::new();
    async fn cached_online(cache: &mut HashMap<u32, bool>, player_id: u32) -> bool {
        if let Some(value) = cache.get(&player_id) {
            return *value;
        }
        let value = player_online(player_id).await;
        cache.insert(player_id, value);
        value
    }

    let mut enriched = Vec::with_capacity(visible.len());
    for data in visible {
        let sender_name = user_name_map.get(&data.sender).cloned().unwrap_or_default();
        let receiver_name = user_name_map
            .get(&data.receiver)
            .cloned()
            .unwrap_or_default();
        let sender_online = cached_online(&mut online_cache, data.sender).await;
        let receiver_online = cached_online(&mut online_cache, data.receiver).await;
        let (listen_status, listen_error) = listen_status_of(&data, receiver_online);
        enriched.push((
            data,
            sender_name,
            receiver_name,
            sender_online,
            receiver_online,
            listen_status,
            listen_error,
        ));
    }

    if query.has_filter() {
        enriched.retain(|(data, sender_name, receiver_name, _, _, listen_status, _)| {
            list_query::tunnel_matches(
                &TunnelMatchInput {
                    id: data.id,
                    source: &data.source,
                    endpoint: &data.endpoint,
                    description: &data.description,
                    tunnel_type: data.tunnel_type,
                    enabled: data.enabled,
                    sender: data.sender,
                    receiver: data.receiver,
                    sender_name,
                    receiver_name,
                    listen_status,
                },
                &query,
            )
        });
        enriched.sort_by_key(|(data, _, _, _, _, _, _)| data.id);
    }

    let total_count = enriched.len();
    let page = list_query::slice_page(&enriched, page_number, page_size);

    let mut tunnels: Vec<proto::TunnelListItem> = Vec::with_capacity(page.len());
    for (data, sender_name, receiver_name, sender_online, receiver_online, listen_status, listen_error) in page
    {
        let custom_mapping: HashMap<String, String> =
            serde_json::from_str(&data.custom_mapping).map_or(HashMap::new(), |x| x);
        let available = data.enabled == 1 && sender_online && receiver_online;
        tunnels.push(proto::TunnelListItem {
            id: data.id,
            source: data.source,
            endpoint: data.endpoint,
            enabled: data.enabled == 1,
            sender: data.sender,
            receiver: data.receiver,
            sender_name,
            receiver_name,
            description: data.description,
            tunnel_type: data.tunnel_type,
            username: data.username,
            is_compressed: data.is_compressed == 1,
            encryption_method: data.encryption_method,
            custom_mapping,
            sender_online,
            receiver_online,
            available,
            bandwidth_limit: data.bandwidth_limit,
            listen_status: listen_status.to_owned(),
            listen_error,
        });
    }

    Ok(HttpResponse::Ok().json(proto::TunnelListResponse {
        tunnels,
        cur_page_number: req.page_number,
        total_count,
        query_version: proto::LIST_QUERY_VERSION,
    }))
}


fn user_tunnel_allowed(auth: &AuthContext, sender: u32, receiver: u32) -> bool {
    auth.role == "admin"
        || auth
            .user_id
            .is_some_and(|user_id| sender == user_id && (receiver == 0 || receiver == user_id))
}

/// 隧道所属玩家：普通用户创建的隧道 sender 就是自己；sender 为服务端时归 receiver。
fn tunnel_owner(sender: u32, receiver: u32) -> u32 {
    if sender != 0 {
        sender
    } else {
        receiver
    }
}

async fn user_can_manage_tunnel(auth: &AuthContext, tunnel_id: u32) -> bool {
    if auth.role == "admin" {
        return true;
    }

    let Some(user_id) = auth.user_id else {
        return false;
    };

    GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .any(|it| {
            it.id == tunnel_id
                && it.sender == user_id
                && (it.receiver == 0 || it.receiver == user_id)
        })
}

pub(super) async fn tunnel_detail(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelDetailRequest>(&body)?;
    if auth.role != "admin" && !user_can_manage_tunnel(&auth, req.id).await {
        return Ok(forbidden_response());
    }
    let tunnel = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .find(|it| it.id == req.id)
        .map(|data| {
            let custom_mapping: HashMap<String, String> =
                serde_json::from_str(&data.custom_mapping).map_or(HashMap::new(), |x| x);

            proto::TunnelDetailItem {
                id: data.id,
                source: data.source.clone(),
                endpoint: data.endpoint.clone(),
                enabled: data.enabled == 1,
                sender: data.sender,
                receiver: data.receiver,
                description: data.description.clone(),
                tunnel_type: data.tunnel_type,
                password: data.password.clone(),
                username: data.username.clone(),
                is_compressed: data.is_compressed == 1,
                encryption_method: data.encryption_method.clone(),
                custom_mapping,
                sender_online: false,
                receiver_online: false,
                available: false,
                bandwidth_limit: data.bandwidth_limit,
            }
        });
    let tunnel = if let Some(mut tunnel) = tunnel {
        tunnel.sender_online = player_online(tunnel.sender).await;
        tunnel.receiver_online = player_online(tunnel.receiver).await;
        tunnel.available = tunnel.enabled && tunnel.sender_online && tunnel.receiver_online;
        Some(tunnel)
    } else {
        None
    };

    Ok(HttpResponse::Ok().json(proto::TunnelDetailResponse { tunnel }))
}

pub(super) async fn remove_tunnel(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelRemoveReq>(&body)?;
    if !user_can_manage_tunnel(&auth, req.id).await {
        return Ok(forbidden_response());
    }
    let old_tunnel = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .find(|item| item.id == req.id)
        .cloned();
    match GLOBAL_MANAGER.tunnel_manager.delete_tunnel(req.id).await {
        Ok(()) => {
            record_operation(
                "remove_tunnel",
                "tunnel",
                req.id,
                &old_tunnel
                    .as_ref()
                    .map(|item| format!("#{} {}", item.id, item.source))
                    .unwrap_or_else(|| format!("#{}", req.id)),
                &old_tunnel
                    .as_ref()
                    .map(build_tunnel_snapshot)
                    .unwrap_or_else(|| "old tunnel not found".to_owned()),
            )
            .await;
            Ok(HttpResponse::Ok().json(proto::GeneralResponse {
                code: 0,
                msg: "Success".into(),
            }))
        }
        Err(err) => Ok(HttpResponse::Ok().json(proto::GeneralResponse {
            code: -1,
            msg: err.to_string(),
        })),
    }
}

pub(super) async fn add_tunnel(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelAddReq>(&body)?;
    if !user_tunnel_allowed(&auth, req.sender, req.receiver) {
        return Ok(forbidden_response());
    }
    // 只有管理员能指定限速；其余情况使用隧道所属玩家的默认限速
    let bandwidth_limit = match req.bandwidth_limit {
        Some(limit) if auth.role == "admin" => limit,
        _ => GLOBAL_MANAGER
            .player_manager
            .default_bandwidth_limit(tunnel_owner(req.sender, req.receiver))
            .await
            .map_err(|err| actix_web::error::ErrorInternalServerError(err.to_string()))?,
    };
    let mut new_tunnel = tunnel::Model {
        source: req.source,
        endpoint: req.endpoint,
        id: 0,
        enabled: req.enabled,
        sender: req.sender,
        receiver: req.receiver,
        description: req.description,
        tunnel_type: req.tunnel_type,
        password: req.password,
        username: req.username,
        is_compressed: req.is_compressed,
        custom_mapping: serde_json::to_string(&req.custom_mapping).map_or("".to_string(), |x| x),
        encryption_method: req.encryption_method,
        bandwidth_limit,
    };
    let source = new_tunnel.source.clone();
    match GLOBAL_MANAGER
        .tunnel_manager
        .add_tunnel(new_tunnel.clone())
        .await
    {
        Ok(tunnel_id) => {
            new_tunnel.id = tunnel_id;
            record_operation(
                "add_tunnel",
                "tunnel",
                tunnel_id,
                &format!("#{} {}", tunnel_id, source),
                &build_tunnel_snapshot(&new_tunnel),
            )
            .await;
            Ok(HttpResponse::Ok().json(mutate_success(Some(tunnel_id)).await))
        }
        Err(err) => Ok(HttpResponse::Ok().json(proto::GeneralResponse {
            code: -1,
            msg: err.to_string(),
        })),
    }
}

fn tunnel_type_name(tunnel_type: u32) -> &'static str {
    match tunnel_type {
        0 => "TCP",
        1 => "UDP",
        2 => "SOCKS5",
        3 => "HTTP",
        _ => "Unknown",
    }
}

fn push_change<T: std::fmt::Display + PartialEq>(
    changes: &mut Vec<String>,
    label: &str,
    old: T,
    new: T,
) {
    if old != new {
        changes.push(format!("{}: {} -> {}", label, old, new));
    }
}

fn build_tunnel_update_detail(old: &tunnel::Model, new: &tunnel::Model) -> String {
    let mut changes = Vec::new();

    push_change(&mut changes, "source", &old.source, &new.source);
    push_change(&mut changes, "endpoint", &old.endpoint, &new.endpoint);
    push_change(
        &mut changes,
        "enabled",
        bool_text(old.enabled == 1),
        bool_text(new.enabled == 1),
    );
    push_change(&mut changes, "sender", old.sender, new.sender);
    push_change(&mut changes, "receiver", old.receiver, new.receiver);
    push_change(
        &mut changes,
        "type",
        tunnel_type_name(old.tunnel_type),
        tunnel_type_name(new.tunnel_type),
    );
    push_change(&mut changes, "username", &old.username, &new.username);
    if old.password != new.password {
        changes.push("password: changed".to_owned());
    }
    push_change(
        &mut changes,
        "compression",
        bool_text(old.is_compressed == 1),
        bool_text(new.is_compressed == 1),
    );
    push_change(
        &mut changes,
        "encryption",
        &old.encryption_method,
        &new.encryption_method,
    );
    push_change(
        &mut changes,
        "mapping",
        &old.custom_mapping,
        &new.custom_mapping,
    );
    push_change(
        &mut changes,
        "description",
        &old.description,
        &new.description,
    );
    push_change(
        &mut changes,
        "bandwidth limit",
        bandwidth_limit_text(old.bandwidth_limit),
        bandwidth_limit_text(new.bandwidth_limit),
    );

    if changes.is_empty() {
        "no changes".to_owned()
    } else {
        changes.join("; ")
    }
}

fn build_tunnel_snapshot(tunnel: &tunnel::Model) -> String {
    let mut parts = vec![
        format!("source: {}", tunnel.source),
        format!("endpoint: {}", tunnel.endpoint),
        format!("enabled: {}", bool_text(tunnel.enabled == 1)),
        format!("sender: {}", tunnel.sender),
        format!("receiver: {}", tunnel.receiver),
        format!("type: {}", tunnel_type_name(tunnel.tunnel_type)),
        format!("username: {}", tunnel.username),
        format!(
            "password: {}",
            if tunnel.password.is_empty() {
                "empty"
            } else {
                "set"
            }
        ),
        format!("compression: {}", bool_text(tunnel.is_compressed == 1)),
        format!("encryption: {}", tunnel.encryption_method),
        format!(
            "bandwidth limit: {}",
            bandwidth_limit_text(tunnel.bandwidth_limit)
        ),
    ];

    if !tunnel.custom_mapping.is_empty() && tunnel.custom_mapping != "{}" {
        parts.push(format!("mapping: {}", tunnel.custom_mapping));
    }
    if !tunnel.description.is_empty() {
        parts.push(format!("description: {}", tunnel.description));
    }

    parts.join("; ")
}

pub(super) async fn update_tunnel(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelUpdateReq>(&body)?;
    if !user_can_manage_tunnel(&auth, req.id).await
        || !user_tunnel_allowed(&auth, req.sender, req.receiver)
    {
        return Ok(forbidden_response());
    }
    let source = req.source.clone();
    let old_tunnel = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .find(|item| item.id == req.id)
        .cloned();
    // 只有管理员能修改限速，其余情况保持原值
    let bandwidth_limit = match req.bandwidth_limit {
        Some(limit) if auth.role == "admin" => limit,
        _ => old_tunnel.as_ref().map_or(0, |old| old.bandwidth_limit),
    };
    let new_tunnel = tunnel::Model {
        source: req.source,
        endpoint: req.endpoint,
        id: req.id,
        enabled: req.enabled,
        sender: req.sender,
        receiver: req.receiver,
        description: req.description,
        tunnel_type: req.tunnel_type,
        password: req.password,
        username: req.username,
        is_compressed: req.is_compressed,
        custom_mapping: serde_json::to_string(&req.custom_mapping).map_or("".to_string(), |x| x),
        encryption_method: req.encryption_method,
        bandwidth_limit,
    };
    let mut log_tunnel = new_tunnel.clone();
    if req.preserve_password.unwrap_or(false) && log_tunnel.password.is_empty() {
        if let Some(old) = &old_tunnel {
            log_tunnel.password = old.password.clone();
        }
    }
    let detail = old_tunnel
        .as_ref()
        .map(|old| build_tunnel_update_detail(old, &log_tunnel))
        .unwrap_or_else(|| "old tunnel not found".to_owned());

    match GLOBAL_MANAGER
        .tunnel_manager
        .update_tunnel(new_tunnel, req.preserve_password.unwrap_or(false))
        .await
    {
        Ok(()) => {
            record_operation(
                "update_tunnel",
                "tunnel",
                req.id,
                &format!("#{} {}", req.id, source),
                &detail,
            )
            .await;
            Ok(HttpResponse::Ok().json(mutate_success(Some(req.id)).await))
        }
        Err(err) => Ok(HttpResponse::Ok().json(proto::GeneralResponse {
            code: -1,
            msg: err.to_string(),
        })),
    }
}

pub(super) async fn update_tunnel_status(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelStatusUpdateReq>(&body)?;
    if !user_can_manage_tunnel(&auth, req.id).await {
        return Ok(forbidden_response());
    }
    let old_enabled = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .find(|item| item.id == req.id)
        .map(|item| item.enabled);
    if let Err(err) = GLOBAL_MANAGER
        .tunnel_manager
        .update_tunnel_status(req.id, req.enabled)
        .await
    {
        Ok(HttpResponse::Ok().json(proto::GeneralResponse {
            code: -1,
            msg: err.to_string(),
        }))
    } else {
        let detail = old_enabled
            .map(|old| {
                format!(
                    "enabled: {} -> {}",
                    bool_text(old == 1),
                    bool_text(req.enabled == 1)
                )
            })
            .unwrap_or_else(|| format!("enabled: unknown -> {}", bool_text(req.enabled == 1)));
        record_operation(
            "update_tunnel_status",
            "tunnel",
            req.id,
            &format!("#{}", req.id),
            &detail,
        )
        .await;
        Ok(HttpResponse::Ok()
            .json(mutate_success(if req.enabled == 1 { Some(req.id) } else { None }).await))
    }
}

pub(super) async fn tunnel_diagnose(
    identity: Option<Identity>,
    body: String,
) -> actix_web::Result<impl Responder> {
    let auth = auth_context(identity).await?;

    let req = serde_json::from_str::<proto::TunnelDiagnoseRequest>(&body)?;
    if !user_tunnel_allowed(&auth, req.sender, req.receiver) {
        return Ok(forbidden_response());
    }
    if let Some(id) = req.id {
        if !user_can_manage_tunnel(&auth, id).await {
            return Ok(forbidden_response());
        }
    }
    let mut items = Vec::new();

    push_diagnose(
        &mut items,
        "source",
        is_valid_tunnel_source_address(&req.source),
        "Source address is valid",
        "Source address format error",
    );

    let needs_endpoint = matches!(req.tunnel_type, 0 | 1);
    if needs_endpoint {
        push_diagnose(
            &mut items,
            "endpoint",
            is_valid_tunnel_endpoint_address(&req.endpoint),
            "Endpoint address is valid",
            "Endpoint address format error",
        );
    } else {
        items.push(proto::TunnelDiagnoseItem {
            key: "endpoint".to_owned(),
            level: "ok".to_owned(),
            message: "Proxy tunnel does not require endpoint".to_owned(),
        });
    }

    let sender_exists = req.sender == 0 || GLOBAL_MANAGER.player_manager.contain(req.sender);
    let receiver_exists = req.receiver == 0 || GLOBAL_MANAGER.player_manager.contain(req.receiver);
    push_diagnose(
        &mut items,
        "sender",
        sender_exists,
        "Sender exists",
        "Sender player does not exist",
    );
    push_diagnose(
        &mut items,
        "receiver",
        receiver_exists,
        "Receiver exists",
        "Receiver player does not exist",
    );

    let sender_online = player_online(req.sender).await;
    let receiver_online = player_online(req.receiver).await;
    push_runtime_diagnose(&mut items, "sender_online", sender_online, req.sender);
    push_runtime_diagnose(&mut items, "receiver_online", receiver_online, req.receiver);

    let port_conflict = GLOBAL_MANAGER
        .tunnel_manager
        .has_port_conflict(
            req.receiver,
            &req.source,
            req.id,
            crate::global::manager::tunnel::is_udp_tunnel_type(req.tunnel_type),
        )
        .await;
    push_diagnose(
        &mut items,
        "port",
        !port_conflict,
        "Listen port is available",
        "Listen port already in use",
    );

    let ok = items.iter().all(|item| item.level != "error");
    Ok(HttpResponse::Ok().json(proto::TunnelDiagnoseResponse { ok, items }))
}

fn push_diagnose(
    items: &mut Vec<proto::TunnelDiagnoseItem>,
    key: &str,
    ok: bool,
    ok_message: &str,
    error_message: &str,
) {
    items.push(proto::TunnelDiagnoseItem {
        key: key.to_owned(),
        level: if ok { "ok" } else { "error" }.to_owned(),
        message: if ok { ok_message } else { error_message }.to_owned(),
    });
}

fn push_runtime_diagnose(
    items: &mut Vec<proto::TunnelDiagnoseItem>,
    key: &str,
    online: bool,
    player_id: u32,
) {
    let (level, message) = if player_id == 0 {
        ("ok", "Server endpoint is available")
    } else if online {
        ("ok", "Player is online")
    } else {
        ("warn", "Player is offline now")
    };

    items.push(proto::TunnelDiagnoseItem {
        key: key.to_owned(),
        level: level.to_owned(),
        message: message.to_owned(),
    });
}

/// 计算通道监听状态：disabled / offline / listening / failed / unknown（旧客户端不上报）
fn listen_status_of(t: &tunnel::Model, receiver_online: bool) -> (&'static str, String) {
    if t.enabled != 1 {
        return ("disabled", String::new());
    }
    if t.receiver != 0 && !receiver_online {
        return ("offline", String::new());
    }
    match GLOBAL_MANAGER.proxy_manager.get_inlet_status(t.id) {
        Some(status) if status.ok => ("listening", String::new()),
        Some(status) => ("failed", status.error),
        None => ("unknown", String::new()),
    }
}

/// 新增/修改/启用成功后，短暂等待监听结果（服务端入口立即可得，客户端入口最多等 2 秒）。
/// 监听失败时返回 code = 2（配置已保存，但监听失败），msg 为原因。
async fn mutate_success(tunnel_id: Option<u32>) -> proto::GeneralResponse {
    if let Some(tunnel_id) = tunnel_id {
        if let Some(err) = wait_listen_result(tunnel_id).await {
            return proto::GeneralResponse {
                code: 2,
                msg: format!("saved, but listen failed: {err}"),
            };
        }
    }
    proto::GeneralResponse {
        code: 0,
        msg: "Success".into(),
    }
}

async fn wait_listen_result(tunnel_id: u32) -> Option<String> {
    let tunnel = GLOBAL_MANAGER
        .tunnel_manager
        .tunnels
        .read()
        .await
        .iter()
        .find(|t| t.id == tunnel_id)
        .cloned()?;
    if tunnel.enabled != 1 {
        return None;
    }
    if tunnel.receiver != 0 && !player_online(tunnel.receiver).await {
        return None;
    }
    for _ in 0..20 {
        if let Some(status) = GLOBAL_MANAGER.proxy_manager.get_inlet_status(tunnel_id) {
            return if status.ok { None } else { Some(status.error) };
        }
        if tunnel.receiver == 0 {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    None
}
