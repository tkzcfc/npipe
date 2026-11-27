use super::{Peer, PeerConnectionKind};
use crate::global::manager::proxy::ProxyManager;
use crate::global::manager::GLOBAL_MANAGER;
use log::warn;
use np_proto::message_map::{get_message_size, MessageType};
use np_proto::utils::message_bridge;
use std::sync::atomic::Ordering;

impl Peer {
    // 收到玩家向服务器推送消息
    pub(crate) async fn handle_push(&self, message: MessageType) -> anyhow::Result<()> {
        // 在 message 被 move 之前计算代理流量大小
        let proxy_bytes = get_message_size(&message) as u64 + 13;

        if let MessageType::GenericTransportClosedNtf(ntf) = &message {
            if self.connection_kind == PeerConnectionKind::Control {
                if let Some(player) = &self.player {
                    let mut player = player.write().await;
                    if player.get_session_id() == self.session_id {
                        player.peer_closed_forward_connection(ntf.connection_id);
                    }
                }
            }
            return Ok(());
        }

        // 客户端入口监听状态上报
        if let MessageType::ClientServerInletStatusNtf(ntf) = &message {
            let Some(player) = &self.player else {
                return Ok(());
            };
            let my_player_id = player.read().await.get_player_id();
            let is_receiver = GLOBAL_MANAGER
                .tunnel_manager
                .tunnels
                .read()
                .await
                .iter()
                .any(|t| t.id == ntf.tunnel_id && t.receiver == my_player_id);
            if is_receiver {
                if !ntf.ok {
                    warn!(
                        "client inlet listen failed: player={my_player_id}, tunnel={}, addr={}, error={}",
                        ntf.tunnel_id, ntf.listen_addr, ntf.error
                    );
                }
                GLOBAL_MANAGER.proxy_manager.set_inlet_status(
                    ntf.tunnel_id,
                    my_player_id,
                    ntf.ok,
                    ntf.error.clone(),
                    ntf.listen_addr.clone(),
                );
            } else {
                warn!(
                    "reject inlet status report: player={my_player_id}, tunnel={}",
                    ntf.tunnel_id
                );
            }
            return Ok(());
        }

        let proxy_session_id = message_bridge::pb_proxy_session_key(&message);
        let proxy_is_disconnect = message_bridge::pb_proxy_is_disconnect(&message);

        if let Some((msg, tunnel_id)) = message_bridge::pb_2_proxy_message(message) {
            if self.player.is_none() {
                return Ok(());
            }

            // 统计入站代理流量
            if let Some(ref rx) = self.traffic_rx {
                rx.fetch_add(proxy_bytes, Ordering::Relaxed);
            }
            // 当前推送连接所属的玩家 ID，用于租户校验
            let my_player_id = self.player.as_ref().unwrap().read().await.get_player_id();

            // 先提取需要的数据，立即 drop 读锁，再调用 send_proxy_message
            // 原代码在持有 tunnels.read() Guard 时调用 send_proxy_message，该函数内部
            // 有 player_manager 查找和 await，导致读锁被跨 await 持有。
            let found = {
                let guard = GLOBAL_MANAGER.tunnel_manager.tunnels.read().await;
                guard.iter().find(|x| x.id == tunnel_id).map(|tunnel| {
                    let (from, to) = if message_bridge::is_i2o_message(&msg) {
                        (tunnel.receiver, tunnel.sender)
                    } else {
                        (tunnel.sender, tunnel.receiver)
                    };
                    (from, to, tunnel.id)
                })
            }; // ← 读锁在此 drop

            if let Some((from_player_id, to_player_id, id)) = found {
                // 租户校验：推送方必须是该隧道当前方向的合法发起端，否则丢弃，
                // 防止任意登录用户伪造 tunnel_id 让服务端出口连接内网地址（跨租户 SSRF/注入）。
                if from_player_id != my_player_id {
                    warn!(
                        "reject cross-tenant proxy push: player={my_player_id}, tunnel={id}, expected_owner={from_player_id}"
                    );
                    return Ok(());
                }
                if let (Some(player), Some(session_id)) = (&self.player, proxy_session_id) {
                    if proxy_is_disconnect {
                        // 故障路径的断开通知也允许通过控制连接完成清理。
                        player.write().await.unbind_forward_session(session_id);
                    } else if self.connection_kind == PeerConnectionKind::Forward
                        && !player
                            .read()
                            .await
                            .touch_forward_session(session_id, self.connection_id)
                    {
                        player
                            .write()
                            .await
                            .bind_forward_session(session_id, self.connection_id);
                    }
                }
                ProxyManager::send_proxy_message(from_player_id, to_player_id, id, msg).await;
            }
        }
        Ok(())
    }
}
