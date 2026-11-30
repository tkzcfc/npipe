use crate::generic;
use crate::message_map::MessageType;
use bytes::Bytes;
use np_base::proxy::ProxyMessage;

pub fn proxy_message_2_pb(proxy_message: ProxyMessage, tunnel_id: u32) -> MessageType {
    match proxy_message {
        ProxyMessage::I2oConnect(session_id, tunnel_type, is_tcp, is_compressed, addr, encryption_method, encryption_key, client_addr) => {
            MessageType::GenericI2oConnect(generic::I2oConnect {
                tunnel_id,
                session_id,
                tunnel_type: tunnel_type as u32,
                addr,
                is_tcp,
                is_compressed,
                encryption_method,
                encryption_key,
                client_addr,
            })
        }
        ProxyMessage::O2iConnect(session_id, success, error_info) => MessageType::GenericO2iConnect(generic::O2iConnect {
            tunnel_id,
            session_id,
            success,
            error_info,
        }),
        ProxyMessage::I2oSendData(session_id, data) => MessageType::GenericI2oSendData(generic::I2oSendData {
            tunnel_id,
            session_id,
            data: data.to_vec(),
        }),
        ProxyMessage::I2oSendToData(session_id, data, target_addr) => MessageType::GenericI2oSendToData(generic::I2oSendToData {
            tunnel_id,
            session_id,
            data: data.to_vec(),
            target_addr,
        }),
        ProxyMessage::O2iSendDataResult(session_id, data_len) => MessageType::GenericO2iSendDataResult(generic::O2iSendDataResult {
            tunnel_id,
            session_id,
            data_len: data_len as u32,
        }),
        ProxyMessage::O2iRecvData(session_id, data) => MessageType::GenericO2iRecvData(generic::O2iRecvData {
            tunnel_id,
            session_id,
            data: data.to_vec(),
        }),
        ProxyMessage::O2iRecvDataFrom(session_id, data, remote_addr) => MessageType::GenericO2iRecvDataFrom(generic::O2iRecvDataFrom {
            tunnel_id,
            session_id,
            data: data.to_vec(),
            remote_addr,
        }),
        ProxyMessage::I2oRecvDataResult(session_id, data_len) => MessageType::GenericI2oRecvDataResult(generic::I2oRecvDataResult {
            tunnel_id,
            session_id,
            data_len: data_len as u32,
        }),
        ProxyMessage::I2oDisconnect(session_id) => MessageType::GenericI2oDisconnect(generic::I2oDisconnect { tunnel_id, session_id }),
        ProxyMessage::O2iDisconnect(session_id) => MessageType::GenericO2iDisconnect(generic::O2iDisconnect { tunnel_id, session_id }),
    }
}

pub fn pb_2_proxy_message(message: MessageType) -> Option<(ProxyMessage, u32)> {
    match message {
        MessageType::GenericI2oConnect(msg) => {
            // Do not narrow an untrusted u32 to u8: values such as 256 would
            // otherwise alias the valid TCP tunnel type (0).
            if !matches!(msg.tunnel_type, 0..=3) {
                return None;
            }
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericI2oSendData(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericI2oSendToData(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericI2oRecvDataResult(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericI2oDisconnect(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericO2iConnect(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericO2iRecvData(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }

        MessageType::GenericO2iRecvDataFrom(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericO2iDisconnect(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        MessageType::GenericO2iSendDataResult(msg) => {
            let tunnel_id = msg.tunnel_id;
            Some((msg.into(), tunnel_id))
        }
        _ => None,
    }
}

pub fn is_i2o_message(proxy_message: &ProxyMessage) -> bool {
    match proxy_message {
        ProxyMessage::I2oConnect(..) | ProxyMessage::I2oSendData(..) | ProxyMessage::I2oSendToData(..) | ProxyMessage::I2oDisconnect(..) | ProxyMessage::I2oRecvDataResult(..) => {
            true
        }

        ProxyMessage::O2iConnect(..)
        | ProxyMessage::O2iSendDataResult(..)
        | ProxyMessage::O2iRecvData(..)
        | ProxyMessage::O2iRecvDataFrom(..)
        | ProxyMessage::O2iDisconnect(..) => false,
    }
}

/// 会话 ID 仅在创建它的进程内唯一；共享连接上的路由必须同时包含隧道 ID。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ProxySessionKey {
    pub tunnel_id: u32,
    pub session_id: u32,
}

impl std::fmt::Display for ProxySessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.tunnel_id, self.session_id)
    }
}

pub fn pb_proxy_session_key(message: &MessageType) -> Option<ProxySessionKey> {
    let (tunnel_id, session_id) = match message {
        MessageType::GenericI2oConnect(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericO2iConnect(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericI2oSendData(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericO2iRecvData(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericI2oDisconnect(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericO2iDisconnect(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericO2iSendDataResult(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericI2oRecvDataResult(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericI2oSendToData(msg) => (msg.tunnel_id, msg.session_id),
        MessageType::GenericO2iRecvDataFrom(msg) => (msg.tunnel_id, msg.session_id),
        _ => return None,
    };
    Some(ProxySessionKey { tunnel_id, session_id })
}

/// 从 PB 代理消息中提取代理会话 ID。连接池路由请使用 `pb_proxy_session_key`。
pub fn pb_proxy_session_id(message: &MessageType) -> Option<u32> {
    match message {
        MessageType::GenericI2oConnect(msg) => Some(msg.session_id),
        MessageType::GenericO2iConnect(msg) => Some(msg.session_id),
        MessageType::GenericI2oSendData(msg) => Some(msg.session_id),
        MessageType::GenericO2iRecvData(msg) => Some(msg.session_id),
        MessageType::GenericI2oDisconnect(msg) => Some(msg.session_id),
        MessageType::GenericO2iDisconnect(msg) => Some(msg.session_id),
        MessageType::GenericO2iSendDataResult(msg) => Some(msg.session_id),
        MessageType::GenericI2oRecvDataResult(msg) => Some(msg.session_id),
        MessageType::GenericI2oSendToData(msg) => Some(msg.session_id),
        MessageType::GenericO2iRecvDataFrom(msg) => Some(msg.session_id),
        _ => None,
    }
}

/// 判断 PB 代理消息是否表示会话断开。
pub fn pb_proxy_is_disconnect(message: &MessageType) -> bool {
    matches!(message, MessageType::GenericI2oDisconnect(_) | MessageType::GenericO2iDisconnect(_))
}

#[cfg(test)]
mod tests {
    use super::pb_2_proxy_message;
    use crate::generic;
    use crate::message_map::MessageType;
    use prost::Message;

    #[derive(Clone, PartialEq, Message)]
    struct LegacyPoolSettings {
        #[prost(uint32, tag = "4")]
        transport_max_connections: u32,
    }

    #[test]
    fn minimum_connection_negotiation_is_wire_compatible_with_older_peers() {
        let legacy = LegacyPoolSettings { transport_max_connections: 4 }.encode_to_vec();
        assert_eq!(crate::client_server::LoginReq::decode(legacy.as_slice()).unwrap().transport_min_connections, 0);
        assert_eq!(crate::server_client::LoginAck::decode(legacy.as_slice()).unwrap().transport_min_connections, 0);
        assert!(!crate::client_server::LoginReq::decode(legacy.as_slice()).unwrap().support_transport_close);
        assert!(!crate::server_client::LoginAck::decode(legacy.as_slice()).unwrap().support_transport_close);
        let request = crate::client_server::LoginReq {
            transport_max_connections: 4,
            transport_min_connections: 2,
            support_transport_close: true,
            ..Default::default()
        }
        .encode_to_vec();
        let response = crate::server_client::LoginAck {
            transport_max_connections: 4,
            transport_min_connections: 2,
            support_transport_close: true,
            ..Default::default()
        }
        .encode_to_vec();
        assert_eq!(LegacyPoolSettings::decode(request.as_slice()).unwrap().transport_max_connections, 4);
        assert_eq!(LegacyPoolSettings::decode(response.as_slice()).unwrap().transport_max_connections, 4);
    }

    #[test]
    fn path_retirement_notification_round_trips_through_the_message_map() {
        use crate::message_map::{decode_message, encode_message, MessageType};
        let message = MessageType::GenericTransportClosedNtf(crate::generic::TransportClosedNtf {
            connection_id: 123,
            reason: "idle".into(),
        });
        let (id, bytes) = encode_message(&message).unwrap();
        assert_eq!(id, 150016);
        assert!(matches!(decode_message(id, &bytes).unwrap(),
            MessageType::GenericTransportClosedNtf(msg) if msg.connection_id == 123 && msg.reason == "idle"));
    }

    #[test]
    fn i2o_connect_conversion_rejects_unknown_and_out_of_range_types() {
        for tunnel_type in [4, 255, 256, u32::MAX] {
            let message = MessageType::GenericI2oConnect(generic::I2oConnect {
                tunnel_type,
                ..Default::default()
            });
            assert!(pb_2_proxy_message(message).is_none(), "type {tunnel_type}");
        }

        for tunnel_type in 0..=3 {
            let message = MessageType::GenericI2oConnect(generic::I2oConnect {
                tunnel_type,
                ..Default::default()
            });
            assert!(pb_2_proxy_message(message).is_some(), "type {tunnel_type}");
        }
    }

    #[test]
    fn infallible_i2o_connect_conversion_uses_unknown_sentinel_for_invalid_types() {
        for tunnel_type in [4, 256, u32::MAX] {
            let proxy_message = generic::I2oConnect {
                tunnel_type,
                ..Default::default()
            }
            .into();
            assert!(matches!(proxy_message, np_base::proxy::ProxyMessage::I2oConnect(_, 255, ..)));
        }
    }
}

impl From<generic::I2oConnect> for ProxyMessage {
    fn from(msg: generic::I2oConnect) -> Self {
        // `From` cannot report an error, so preserve invalidity with the
        // UNKNOWN sentinel rather than allowing truncation to a valid type.
        let tunnel_type = u8::try_from(msg.tunnel_type).ok().filter(|tunnel_type| *tunnel_type <= 3).unwrap_or(u8::MAX);
        ProxyMessage::I2oConnect(
            msg.session_id,
            tunnel_type,
            msg.is_tcp,
            msg.is_compressed,
            msg.addr,
            msg.encryption_method,
            msg.encryption_key,
            msg.client_addr,
        )
    }
}

impl From<generic::O2iConnect> for ProxyMessage {
    fn from(msg: generic::O2iConnect) -> Self {
        ProxyMessage::O2iConnect(msg.session_id, msg.success, msg.error_info)
    }
}

impl From<generic::I2oSendData> for ProxyMessage {
    fn from(msg: generic::I2oSendData) -> Self {
        ProxyMessage::I2oSendData(msg.session_id, Bytes::from(msg.data))
    }
}

impl From<generic::I2oSendToData> for ProxyMessage {
    fn from(msg: generic::I2oSendToData) -> Self {
        ProxyMessage::I2oSendToData(msg.session_id, Bytes::from(msg.data), msg.target_addr)
    }
}

impl From<generic::O2iSendDataResult> for ProxyMessage {
    fn from(msg: generic::O2iSendDataResult) -> Self {
        ProxyMessage::O2iSendDataResult(msg.session_id, msg.data_len as usize)
    }
}

impl From<generic::O2iRecvData> for ProxyMessage {
    fn from(msg: generic::O2iRecvData) -> Self {
        ProxyMessage::O2iRecvData(msg.session_id, Bytes::from(msg.data))
    }
}

impl From<generic::O2iRecvDataFrom> for ProxyMessage {
    fn from(msg: generic::O2iRecvDataFrom) -> Self {
        ProxyMessage::O2iRecvDataFrom(msg.session_id, Bytes::from(msg.data), msg.remote_addr)
    }
}

impl From<generic::I2oRecvDataResult> for ProxyMessage {
    fn from(msg: generic::I2oRecvDataResult) -> Self {
        ProxyMessage::I2oRecvDataResult(msg.session_id, msg.data_len as usize)
    }
}

impl From<generic::I2oDisconnect> for ProxyMessage {
    fn from(msg: generic::I2oDisconnect) -> Self {
        ProxyMessage::I2oDisconnect(msg.session_id)
    }
}

impl From<generic::O2iDisconnect> for ProxyMessage {
    fn from(msg: generic::O2iDisconnect) -> Self {
        ProxyMessage::O2iDisconnect(msg.session_id)
    }
}
