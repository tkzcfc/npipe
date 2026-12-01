//! UDP socket 公共处理：接收错误分类与 Windows 下的 ICMP 复位设置。

#[cfg(windows)]
use log::warn;
use std::io;
use tokio::net::UdpSocket;

/// 连续出现这么多次非瞬时接收错误，视为 socket 不可恢复。
pub const MAX_CONSECUTIVE_RECV_ERRORS: u32 = 32;

/// 对端或路由回送 ICMP 后产生的接收错误。
///
/// 每个 ICMP 事件只报一次错，不会让循环空转，所以直接继续接收，不计数也不等待。
/// 典型场景是 Windows 的 WSAECONNRESET (10054)：向已关闭的端口发包后，
/// 错误会落在共享的监听 socket 上，与当前要收的数据无关。
pub fn is_transient_recv_error(err: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        err.kind(),
        ConnectionRefused | ConnectionReset | Interrupted | HostUnreachable | NetworkUnreachable
    ) || matches!(err.raw_os_error(), Some(10052 | 10054) if cfg!(windows)) // WSAENETRESET / WSAECONNRESET
}

/// 新建 UDP socket 后调用。Windows 上关闭 SIO_UDP_CONNRESET，
/// 让 ICMP port unreachable 不再变成 recv 错误；其它平台什么都不做。
pub fn configure(socket: &UdpSocket) {
    #[cfg(windows)]
    if let Err(err) = disable_connreset(socket) {
        warn!("failed to disable SIO_UDP_CONNRESET: {err}");
    }
    #[cfg(not(windows))]
    let _ = socket;
}

#[cfg(windows)]
fn disable_connreset(socket: &UdpSocket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        WSAGetLastError, WSAIoctl, SIO_UDP_CONNRESET, SOCKET, SOCKET_ERROR,
    };

    let enable: u32 = 0; // FALSE
    let mut bytes_returned: u32 = 0;
    // SAFETY: socket 在调用期间有效，输入缓冲区指向栈上的 u32，不使用输出缓冲区和重叠 IO。
    let rc = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as SOCKET,
            SIO_UDP_CONNRESET,
            &enable as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc == SOCKET_ERROR {
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icmp_feedback_errors_are_transient() {
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::Interrupted,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
        ] {
            assert!(is_transient_recv_error(&io::Error::from(kind)), "{kind:?}");
        }
    }

    #[test]
    fn socket_failures_are_not_transient() {
        for kind in [
            io::ErrorKind::InvalidInput,
            io::ErrorKind::NotConnected,
            io::ErrorKind::OutOfMemory,
            io::ErrorKind::Other,
        ] {
            assert!(!is_transient_recv_error(&io::Error::from(kind)), "{kind:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn winsock_reset_codes_are_transient() {
        assert!(is_transient_recv_error(&io::Error::from_raw_os_error(
            10054
        )));
        assert!(is_transient_recv_error(&io::Error::from_raw_os_error(
            10052
        )));
    }

    #[tokio::test]
    async fn configure_accepts_a_fresh_socket() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        configure(&socket);
    }
}
