use super::{Peer, PeerConnectionKind};
use crate::global::manager::proxy::ProxyManager;
use crate::global::manager::GLOBAL_MANAGER;
use log::warn;
use np_base::proxy::crypto::get_method;
use np_base::proxy::inlet::InletProxyType;
use np_base::proxy::ProxyMessage;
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
                    let failed_sessions = {
                        let mut player = player.write().await;
                        if player.get_session_id() == self.session_id {
                            player.peer_closed_forward_connection(ntf.connection_id)
                        } else {
                            Vec::new()
                        }
                    };
                    ProxyManager::fail_forward_sessions(failed_sessions).await;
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

        let unrecognized_connect = match &message {
            MessageType::GenericI2oConnect(connect) if !matches!(connect.tunnel_type, 0..=3) => {
                Some(connect.clone())
            }
            _ => None,
        };
        let Some((msg, tunnel_id)) = message_bridge::pb_2_proxy_message(message).or_else(|| {
            unrecognized_connect.map(|connect| {
                (
                    ProxyMessage::I2oConnect(
                        connect.session_id,
                        u8::MAX,
                        connect.is_tcp,
                        connect.is_compressed,
                        connect.addr,
                        connect.encryption_method,
                        connect.encryption_key,
                        connect.client_addr,
                    ),
                    connect.tunnel_id,
                )
            })
        }) else {
            return Ok(());
        };
        if self.player.is_none() {
            return Ok(());
        }

        // 统计入站代理流量
        if let Some(ref rx) = self.traffic_rx {
            rx.fetch_add(proxy_bytes, Ordering::Relaxed);
        }
        // 当前推送连接所属的玩家 ID，用于租户校验
        let my_player_id = self.player.as_ref().unwrap().read().await.get_player_id();

        // Clone the record and release the tunnel read guard before routing.
        let tunnel = {
            let guard = GLOBAL_MANAGER.tunnel_manager.tunnels.read().await;
            guard.iter().find(|t| t.id == tunnel_id).cloned()
        };

        if let Some(tunnel) = tunnel {
            let (from_player_id, to_player_id) = if message_bridge::is_i2o_message(&msg) {
                (tunnel.receiver, tunnel.sender)
            } else {
                (tunnel.sender, tunnel.receiver)
            };
            // Preserve the direction-specific tenant check before validation or routing.
            if from_player_id != my_player_id {
                warn!(
                    "reject cross-tenant proxy push: player={my_player_id}, tunnel={tunnel_id}, expected_owner={from_player_id}"
                );
                return Ok(());
            }

            let connect_rejection = match &msg {
                ProxyMessage::I2oConnect(..) if tunnel.enabled != 1 => {
                    Some("tunnel is disabled".to_string())
                }
                ProxyMessage::I2oConnect(..) if !valid_i2o_connect(&tunnel, &msg) => {
                    Some("proxy connect does not match tunnel configuration".to_string())
                }
                _ => None,
            };
            if tunnel.enabled != 1 && !matches!(&msg, ProxyMessage::I2oConnect(..)) {
                return Ok(());
            }

            if let (Some(player), Some(session_id)) = (&self.player, proxy_session_id) {
                if proxy_is_disconnect {
                    // 故障路径的断开通知也允许通过控制连接完成清理。
                    player.write().await.on_client_proxy_disconnect(session_id);
                } else if player.read().await.is_failed_forward_session(&session_id) {
                    // 所在路径已断开，两端都已收到断开通知；迟到的数据不能再转发或重新绑定。
                    return Ok(());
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

            if let Some(error_info) = connect_rejection {
                let session_id = proxy_session_id
                    .map(|key| key.session_id)
                    .unwrap_or_default();
                warn!("reject proxy connect: player={my_player_id}, tunnel={tunnel_id}");
                ProxyManager::send_proxy_message(
                    to_player_id,
                    from_player_id,
                    tunnel_id,
                    ProxyMessage::O2iConnect(session_id, false, error_info),
                )
                .await;
                if self.connection_kind == PeerConnectionKind::Forward {
                    if let Some(player) = &self.player {
                        player.write().await.unbind_forward_session(
                            message_bridge::ProxySessionKey {
                                tunnel_id,
                                session_id,
                            },
                        );
                    }
                }
                return Ok(());
            }

            ProxyManager::send_proxy_message(from_player_id, to_player_id, tunnel_id, msg).await;
        }
        Ok(())
    }
}

fn valid_i2o_connect(tunnel: &crate::orm_entity::tunnel::Model, message: &ProxyMessage) -> bool {
    let ProxyMessage::I2oConnect(
        _,
        tunnel_type,
        is_tcp,
        is_compressed,
        addr,
        encryption_method,
        _,
        _,
    ) = message
    else {
        return false;
    };

    if tunnel.tunnel_type > 3
        || u32::from(*tunnel_type) != tunnel.tunnel_type
        || *is_compressed != (tunnel.is_compressed == 1)
        || get_method(encryption_method).to_string()
            != get_method(&tunnel.encryption_method).to_string()
    {
        return false;
    }

    match InletProxyType::from_u32(tunnel.tunnel_type) {
        InletProxyType::TCP => *is_tcp && addr.as_str() == tunnel.endpoint.as_str(),
        InletProxyType::UDP => !*is_tcp && addr.as_str() == tunnel.endpoint.as_str(),
        // SOCKS5 chooses its target and TCP/UDP command per session.
        InletProxyType::SOCKS5 => !addr.trim().is_empty(),
        // HTTP proxy requests also choose a target per session, over TCP.
        InletProxyType::HTTP => *is_tcp && !addr.trim().is_empty(),
        InletProxyType::UNKNOWN => false,
    }
}

#[cfg(test)]
mod tests {
    use super::valid_i2o_connect;
    use np_base::proxy::ProxyMessage;

    fn tunnel(tunnel_type: u32, endpoint: &str) -> crate::orm_entity::tunnel::Model {
        crate::orm_entity::tunnel::Model {
            id: 7,
            source: "127.0.0.1:0".into(),
            endpoint: endpoint.into(),
            enabled: 1,
            sender: 2,
            receiver: 1,
            description: String::new(),
            tunnel_type,
            password: String::new(),
            username: String::new(),
            is_compressed: 1,
            custom_mapping: String::new(),
            encryption_method: "None".into(),
            bandwidth_limit: 0,
        }
    }

    fn connect(tunnel_type: u8, is_tcp: bool, addr: &str) -> ProxyMessage {
        ProxyMessage::I2oConnect(
            42,
            tunnel_type,
            is_tcp,
            true,
            addr.into(),
            "None".into(),
            "generated-per-session-key".into(),
            "127.0.0.1:40000".into(),
        )
    }

    #[test]
    fn fixed_tcp_and_udp_connects_require_exact_target_and_transport() {
        let tcp = tunnel(0, "127.0.0.1:80");
        assert!(valid_i2o_connect(&tcp, &connect(0, true, "127.0.0.1:80")));
        assert!(!valid_i2o_connect(&tcp, &connect(0, true, "127.0.0.1:81")));
        assert!(!valid_i2o_connect(&tcp, &connect(0, false, "127.0.0.1:80")));
        assert!(!valid_i2o_connect(&tcp, &connect(1, false, "127.0.0.1:80")));

        let udp = tunnel(1, "127.0.0.1:53");
        assert!(valid_i2o_connect(&udp, &connect(1, false, "127.0.0.1:53")));
        assert!(!valid_i2o_connect(&udp, &connect(1, true, "127.0.0.1:53")));
        assert!(!valid_i2o_connect(&udp, &connect(0, true, "127.0.0.1:53")));
    }

    #[test]
    fn http_and_socks_connects_keep_dynamic_targets_with_allowed_transports() {
        let http = tunnel(3, "");
        assert!(valid_i2o_connect(
            &http,
            &connect(3, true, "example.com:443")
        ));
        assert!(!valid_i2o_connect(
            &http,
            &connect(3, false, "example.com:443")
        ));

        let socks = tunnel(2, "");
        assert!(valid_i2o_connect(
            &socks,
            &connect(2, true, "example.com:443")
        ));
        assert!(valid_i2o_connect(
            &socks,
            &connect(2, false, "127.0.0.1:53")
        ));
    }

    #[test]
    fn compression_and_encryption_must_match_stored_policy() {
        let config = tunnel(0, "127.0.0.1:80");
        let mut message = connect(0, true, "127.0.0.1:80");
        if let ProxyMessage::I2oConnect(_, _, _, compressed, ..) = &mut message {
            *compressed = false;
        }
        assert!(!valid_i2o_connect(&config, &message));

        let mut message = connect(0, true, "127.0.0.1:80");
        if let ProxyMessage::I2oConnect(_, _, _, _, _, encryption, ..) = &mut message {
            *encryption = "Xor".into();
        }
        assert!(!valid_i2o_connect(&config, &message));
    }

    #[test]
    fn empty_configured_encryption_matches_none_connect_setting() {
        let mut config = tunnel(0, "127.0.0.1:80");
        config.encryption_method.clear();

        assert!(valid_i2o_connect(
            &config,
            &connect(0, true, "127.0.0.1:80")
        ));
    }
}
