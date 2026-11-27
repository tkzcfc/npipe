use bytes::BufMut;
use prost::{DecodeError, Message};

#[derive(Clone)]
pub enum MessageType {
    None,
    ClientServerLoginReq(super::client_server::LoginReq),
    ClientServerRegisterReq(super::client_server::RegisterReq),
    ClientServerManagementLoginReq(super::client_server::ManagementLoginReq),
    ClientServerBindTransportReq(super::client_server::BindTransportReq),
    ClientServerInletStatusNtf(super::client_server::InletStatusNtf),
    ServerClientLoginAck(super::server_client::LoginAck),
    ServerClientManagementLoginAck(super::server_client::ManagementLoginAck),
    ServerClientModifyTunnelNtf(super::server_client::ModifyTunnelNtf),
    ServerClientBindTransportAck(super::server_client::BindTransportAck),
    ServerClientDisconnectNtf(super::server_client::DisconnectNtf),
    GenericSuccess(super::generic::Success),
    GenericFail(super::generic::Fail),
    GenericError(super::generic::Error),
    GenericPing(super::generic::Ping),
    GenericPong(super::generic::Pong),
    GenericI2oConnect(super::generic::I2oConnect),
    GenericO2iConnect(super::generic::O2iConnect),
    GenericI2oSendData(super::generic::I2oSendData),
    GenericO2iRecvData(super::generic::O2iRecvData),
    GenericI2oDisconnect(super::generic::I2oDisconnect),
    GenericO2iDisconnect(super::generic::O2iDisconnect),
    GenericO2iSendDataResult(super::generic::O2iSendDataResult),
    GenericI2oRecvDataResult(super::generic::I2oRecvDataResult),
    GenericI2oSendToData(super::generic::I2oSendToData),
    GenericO2iRecvDataFrom(super::generic::O2iRecvDataFrom),
    GenericTransportClosedNtf(super::generic::TransportClosedNtf),
}

impl MessageType {
    pub fn is_none(&self) -> bool {
        matches!(self, MessageType::None)
    }
}

pub fn get_message_id(message: &MessageType) -> Option<u32> {
    match message {
        MessageType::ClientServerLoginReq(_) => Some(1001u32),
        MessageType::ClientServerRegisterReq(_) => Some(1003u32),
        MessageType::ClientServerManagementLoginReq(_) => Some(1005u32),
        MessageType::ClientServerBindTransportReq(_) => Some(1011u32),
        MessageType::ClientServerInletStatusNtf(_) => Some(1015u32),
        MessageType::ServerClientLoginAck(_) => Some(1002u32),
        MessageType::ServerClientManagementLoginAck(_) => Some(1006u32),
        MessageType::ServerClientModifyTunnelNtf(_) => Some(1008u32),
        MessageType::ServerClientBindTransportAck(_) => Some(1012u32),
        MessageType::ServerClientDisconnectNtf(_) => Some(1014u32),
        MessageType::GenericSuccess(_) => Some(150001u32),
        MessageType::GenericFail(_) => Some(150002u32),
        MessageType::GenericError(_) => Some(150003u32),
        MessageType::GenericPing(_) => Some(150004u32),
        MessageType::GenericPong(_) => Some(150005u32),
        MessageType::GenericI2oConnect(_) => Some(150006u32),
        MessageType::GenericO2iConnect(_) => Some(150007u32),
        MessageType::GenericI2oSendData(_) => Some(150008u32),
        MessageType::GenericO2iRecvData(_) => Some(150009u32),
        MessageType::GenericI2oDisconnect(_) => Some(150010u32),
        MessageType::GenericO2iDisconnect(_) => Some(150011u32),
        MessageType::GenericO2iSendDataResult(_) => Some(150012u32),
        MessageType::GenericI2oRecvDataResult(_) => Some(150013u32),
        MessageType::GenericI2oSendToData(_) => Some(150014u32),
        MessageType::GenericO2iRecvDataFrom(_) => Some(150015u32),
        MessageType::GenericTransportClosedNtf(_) => Some(150016u32),
        _ => None,
    }
}

pub fn decode_message(message_id: u32, bytes: &[u8]) -> Result<MessageType, DecodeError> {
    match message_id {
        1001u32 => match super::client_server::LoginReq::decode(bytes) {
            Ok(message) => Ok(MessageType::ClientServerLoginReq(message)),
            Err(err) => Err(err),
        },
        1003u32 => match super::client_server::RegisterReq::decode(bytes) {
            Ok(message) => Ok(MessageType::ClientServerRegisterReq(message)),
            Err(err) => Err(err),
        },
        1005u32 => match super::client_server::ManagementLoginReq::decode(bytes) {
            Ok(message) => Ok(MessageType::ClientServerManagementLoginReq(message)),
            Err(err) => Err(err),
        },
        1011u32 => match super::client_server::BindTransportReq::decode(bytes) {
            Ok(message) => Ok(MessageType::ClientServerBindTransportReq(message)),
            Err(err) => Err(err),
        },
        1015u32 => match super::client_server::InletStatusNtf::decode(bytes) {
            Ok(message) => Ok(MessageType::ClientServerInletStatusNtf(message)),
            Err(err) => Err(err),
        },
        1002u32 => match super::server_client::LoginAck::decode(bytes) {
            Ok(message) => Ok(MessageType::ServerClientLoginAck(message)),
            Err(err) => Err(err),
        },
        1006u32 => match super::server_client::ManagementLoginAck::decode(bytes) {
            Ok(message) => Ok(MessageType::ServerClientManagementLoginAck(message)),
            Err(err) => Err(err),
        },
        1008u32 => match super::server_client::ModifyTunnelNtf::decode(bytes) {
            Ok(message) => Ok(MessageType::ServerClientModifyTunnelNtf(message)),
            Err(err) => Err(err),
        },
        1012u32 => match super::server_client::BindTransportAck::decode(bytes) {
            Ok(message) => Ok(MessageType::ServerClientBindTransportAck(message)),
            Err(err) => Err(err),
        },
        1014u32 => match super::server_client::DisconnectNtf::decode(bytes) {
            Ok(message) => Ok(MessageType::ServerClientDisconnectNtf(message)),
            Err(err) => Err(err),
        },
        150001u32 => match super::generic::Success::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericSuccess(message)),
            Err(err) => Err(err),
        },
        150002u32 => match super::generic::Fail::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericFail(message)),
            Err(err) => Err(err),
        },
        150003u32 => match super::generic::Error::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericError(message)),
            Err(err) => Err(err),
        },
        150004u32 => match super::generic::Ping::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericPing(message)),
            Err(err) => Err(err),
        },
        150005u32 => match super::generic::Pong::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericPong(message)),
            Err(err) => Err(err),
        },
        150006u32 => match super::generic::I2oConnect::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericI2oConnect(message)),
            Err(err) => Err(err),
        },
        150007u32 => match super::generic::O2iConnect::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericO2iConnect(message)),
            Err(err) => Err(err),
        },
        150008u32 => match super::generic::I2oSendData::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericI2oSendData(message)),
            Err(err) => Err(err),
        },
        150009u32 => match super::generic::O2iRecvData::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericO2iRecvData(message)),
            Err(err) => Err(err),
        },
        150010u32 => match super::generic::I2oDisconnect::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericI2oDisconnect(message)),
            Err(err) => Err(err),
        },
        150011u32 => match super::generic::O2iDisconnect::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericO2iDisconnect(message)),
            Err(err) => Err(err),
        },
        150012u32 => match super::generic::O2iSendDataResult::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericO2iSendDataResult(message)),
            Err(err) => Err(err),
        },
        150013u32 => match super::generic::I2oRecvDataResult::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericI2oRecvDataResult(message)),
            Err(err) => Err(err),
        },
        150014u32 => match super::generic::I2oSendToData::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericI2oSendToData(message)),
            Err(err) => Err(err),
        },
        150015u32 => match super::generic::O2iRecvDataFrom::decode(bytes) {
            Ok(message) => Ok(MessageType::GenericO2iRecvDataFrom(message)),
            Err(err) => Err(err),
        },
        150016u32 => super::generic::TransportClosedNtf::decode(bytes).map(MessageType::GenericTransportClosedNtf),
        _ => Err(DecodeError::new("unknown message id")),
    }
}

pub fn encode_message(message: &MessageType) -> Option<(u32, Vec<u8>)> {
    match message {
        MessageType::ClientServerLoginReq(msg) => Some((1001u32, msg.encode_to_vec())),
        MessageType::ClientServerRegisterReq(msg) => Some((1003u32, msg.encode_to_vec())),
        MessageType::ClientServerManagementLoginReq(msg) => Some((1005u32, msg.encode_to_vec())),
        MessageType::ClientServerBindTransportReq(msg) => Some((1011u32, msg.encode_to_vec())),
        MessageType::ClientServerInletStatusNtf(msg) => Some((1015u32, msg.encode_to_vec())),
        MessageType::ServerClientLoginAck(msg) => Some((1002u32, msg.encode_to_vec())),
        MessageType::ServerClientManagementLoginAck(msg) => Some((1006u32, msg.encode_to_vec())),
        MessageType::ServerClientModifyTunnelNtf(msg) => Some((1008u32, msg.encode_to_vec())),
        MessageType::ServerClientBindTransportAck(msg) => Some((1012u32, msg.encode_to_vec())),
        MessageType::ServerClientDisconnectNtf(msg) => Some((1014u32, msg.encode_to_vec())),
        MessageType::GenericSuccess(msg) => Some((150001u32, msg.encode_to_vec())),
        MessageType::GenericFail(msg) => Some((150002u32, msg.encode_to_vec())),
        MessageType::GenericError(msg) => Some((150003u32, msg.encode_to_vec())),
        MessageType::GenericPing(msg) => Some((150004u32, msg.encode_to_vec())),
        MessageType::GenericPong(msg) => Some((150005u32, msg.encode_to_vec())),
        MessageType::GenericI2oConnect(msg) => Some((150006u32, msg.encode_to_vec())),
        MessageType::GenericO2iConnect(msg) => Some((150007u32, msg.encode_to_vec())),
        MessageType::GenericI2oSendData(msg) => Some((150008u32, msg.encode_to_vec())),
        MessageType::GenericO2iRecvData(msg) => Some((150009u32, msg.encode_to_vec())),
        MessageType::GenericI2oDisconnect(msg) => Some((150010u32, msg.encode_to_vec())),
        MessageType::GenericO2iDisconnect(msg) => Some((150011u32, msg.encode_to_vec())),
        MessageType::GenericO2iSendDataResult(msg) => Some((150012u32, msg.encode_to_vec())),
        MessageType::GenericI2oRecvDataResult(msg) => Some((150013u32, msg.encode_to_vec())),
        MessageType::GenericI2oSendToData(msg) => Some((150014u32, msg.encode_to_vec())),
        MessageType::GenericO2iRecvDataFrom(msg) => Some((150015u32, msg.encode_to_vec())),
        MessageType::GenericTransportClosedNtf(msg) => Some((150016u32, msg.encode_to_vec())),
        _ => None,
    }
}

pub fn get_message_size(message: &MessageType) -> usize {
    match message {
        MessageType::ClientServerLoginReq(msg) => msg.encoded_len(),
        MessageType::ClientServerRegisterReq(msg) => msg.encoded_len(),
        MessageType::ClientServerManagementLoginReq(msg) => msg.encoded_len(),
        MessageType::ClientServerBindTransportReq(msg) => msg.encoded_len(),
        MessageType::ClientServerInletStatusNtf(msg) => msg.encoded_len(),
        MessageType::ServerClientLoginAck(msg) => msg.encoded_len(),
        MessageType::ServerClientManagementLoginAck(msg) => msg.encoded_len(),
        MessageType::ServerClientModifyTunnelNtf(msg) => msg.encoded_len(),
        MessageType::ServerClientBindTransportAck(msg) => msg.encoded_len(),
        MessageType::ServerClientDisconnectNtf(msg) => msg.encoded_len(),
        MessageType::GenericSuccess(msg) => msg.encoded_len(),
        MessageType::GenericFail(msg) => msg.encoded_len(),
        MessageType::GenericError(msg) => msg.encoded_len(),
        MessageType::GenericPing(msg) => msg.encoded_len(),
        MessageType::GenericPong(msg) => msg.encoded_len(),
        MessageType::GenericI2oConnect(msg) => msg.encoded_len(),
        MessageType::GenericO2iConnect(msg) => msg.encoded_len(),
        MessageType::GenericI2oSendData(msg) => msg.encoded_len(),
        MessageType::GenericO2iRecvData(msg) => msg.encoded_len(),
        MessageType::GenericI2oDisconnect(msg) => msg.encoded_len(),
        MessageType::GenericO2iDisconnect(msg) => msg.encoded_len(),
        MessageType::GenericO2iSendDataResult(msg) => msg.encoded_len(),
        MessageType::GenericI2oRecvDataResult(msg) => msg.encoded_len(),
        MessageType::GenericI2oSendToData(msg) => msg.encoded_len(),
        MessageType::GenericO2iRecvDataFrom(msg) => msg.encoded_len(),
        MessageType::GenericTransportClosedNtf(msg) => msg.encoded_len(),
        _ => 0,
    }
}

pub fn encode_raw_message(message: &MessageType, buf: &mut impl BufMut) {
    match message {
        MessageType::ClientServerLoginReq(msg) => msg.encode_raw(buf),
        MessageType::ClientServerRegisterReq(msg) => msg.encode_raw(buf),
        MessageType::ClientServerManagementLoginReq(msg) => msg.encode_raw(buf),
        MessageType::ClientServerBindTransportReq(msg) => msg.encode_raw(buf),
        MessageType::ClientServerInletStatusNtf(msg) => msg.encode_raw(buf),
        MessageType::ServerClientLoginAck(msg) => msg.encode_raw(buf),
        MessageType::ServerClientManagementLoginAck(msg) => msg.encode_raw(buf),
        MessageType::ServerClientModifyTunnelNtf(msg) => msg.encode_raw(buf),
        MessageType::ServerClientBindTransportAck(msg) => msg.encode_raw(buf),
        MessageType::ServerClientDisconnectNtf(msg) => msg.encode_raw(buf),
        MessageType::GenericSuccess(msg) => msg.encode_raw(buf),
        MessageType::GenericFail(msg) => msg.encode_raw(buf),
        MessageType::GenericError(msg) => msg.encode_raw(buf),
        MessageType::GenericPing(msg) => msg.encode_raw(buf),
        MessageType::GenericPong(msg) => msg.encode_raw(buf),
        MessageType::GenericI2oConnect(msg) => msg.encode_raw(buf),
        MessageType::GenericO2iConnect(msg) => msg.encode_raw(buf),
        MessageType::GenericI2oSendData(msg) => msg.encode_raw(buf),
        MessageType::GenericO2iRecvData(msg) => msg.encode_raw(buf),
        MessageType::GenericI2oDisconnect(msg) => msg.encode_raw(buf),
        MessageType::GenericO2iDisconnect(msg) => msg.encode_raw(buf),
        MessageType::GenericO2iSendDataResult(msg) => msg.encode_raw(buf),
        MessageType::GenericI2oRecvDataResult(msg) => msg.encode_raw(buf),
        MessageType::GenericI2oSendToData(msg) => msg.encode_raw(buf),
        MessageType::GenericO2iRecvDataFrom(msg) => msg.encode_raw(buf),
        MessageType::GenericTransportClosedNtf(msg) => msg.encode_raw(buf),
        _ => {}
    }
}

#[cfg(feature = "serde-serialize")]
pub fn serialize_to_json(message: &MessageType) -> serde_json::Result<String> {
    match message {
        MessageType::ClientServerLoginReq(msg) => serde_json::to_string(&msg),
        MessageType::ClientServerRegisterReq(msg) => serde_json::to_string(&msg),
        MessageType::ClientServerManagementLoginReq(msg) => serde_json::to_string(&msg),
        MessageType::ClientServerBindTransportReq(msg) => serde_json::to_string(&msg),
        MessageType::ClientServerInletStatusNtf(msg) => serde_json::to_string(&msg),
        MessageType::ServerClientLoginAck(msg) => serde_json::to_string(&msg),
        MessageType::ServerClientManagementLoginAck(msg) => serde_json::to_string(&msg),
        MessageType::ServerClientModifyTunnelNtf(msg) => serde_json::to_string(&msg),
        MessageType::ServerClientBindTransportAck(msg) => serde_json::to_string(&msg),
        MessageType::ServerClientDisconnectNtf(msg) => serde_json::to_string(&msg),
        MessageType::GenericSuccess(msg) => serde_json::to_string(&msg),
        MessageType::GenericFail(msg) => serde_json::to_string(&msg),
        MessageType::GenericError(msg) => serde_json::to_string(&msg),
        MessageType::GenericPing(msg) => serde_json::to_string(&msg),
        MessageType::GenericPong(msg) => serde_json::to_string(&msg),
        MessageType::GenericI2oConnect(msg) => serde_json::to_string(&msg),
        MessageType::GenericO2iConnect(msg) => serde_json::to_string(&msg),
        MessageType::GenericI2oSendData(msg) => serde_json::to_string(&msg),
        MessageType::GenericO2iRecvData(msg) => serde_json::to_string(&msg),
        MessageType::GenericI2oDisconnect(msg) => serde_json::to_string(&msg),
        MessageType::GenericO2iDisconnect(msg) => serde_json::to_string(&msg),
        MessageType::GenericO2iSendDataResult(msg) => serde_json::to_string(&msg),
        MessageType::GenericI2oRecvDataResult(msg) => serde_json::to_string(&msg),
        MessageType::GenericI2oSendToData(msg) => serde_json::to_string(&msg),
        MessageType::GenericO2iRecvDataFrom(msg) => serde_json::to_string(&msg),
        MessageType::GenericTransportClosedNtf(msg) => serde_json::to_string(&msg),
        _ => Ok("null".into()),
    }
}
