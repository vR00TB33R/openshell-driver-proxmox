//! Bring a network interface up with one rtnetlink request.
//!
//! Sandboxes have only `lo`, which starts down. This avoids shipping `ip`
//! and avoids the `unsafe` an `SIOCSIFFLAGS` ioctl would need.

use nix::errno::Errno;
use nix::sys::socket::{
    AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, recv, sendto, socket,
};
use std::os::fd::AsRawFd;

const RTM_NEWLINK: u16 = 16;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLMSG_ERROR: u16 = 2;
const IFF_UP: u32 = 0x1;
const HEADER_LEN: usize = 16;
const IFINFO_LEN: usize = 16;
/// `nlmsg_len`: header plus `struct ifinfomsg`.
const MESSAGE_LEN: u32 = 32;

/// Encode `RTM_NEWLINK` setting `IFF_UP` on interface `index`.
pub fn link_up_request(index: u32, sequence: u32) -> [u8; HEADER_LEN + IFINFO_LEN] {
    let mut message = [0_u8; HEADER_LEN + IFINFO_LEN];
    // struct nlmsghdr
    message[0..4].copy_from_slice(&MESSAGE_LEN.to_ne_bytes());
    message[4..6].copy_from_slice(&RTM_NEWLINK.to_ne_bytes());
    message[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    message[8..12].copy_from_slice(&sequence.to_ne_bytes());
    // nlmsg_pid stays 0: the message goes to the kernel.
    // struct ifinfomsg: family AF_UNSPEC (0), padding, type 0.
    message[20..24].copy_from_slice(&index.to_ne_bytes());
    message[24..28].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_flags
    message[28..32].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_change
    message
}

/// Decode the kernel's acknowledgement: `Ok(())` or the errno it reported.
pub fn parse_ack(reply: &[u8]) -> Result<(), Errno> {
    if reply.len() < HEADER_LEN + 4 {
        return Err(Errno::EBADMSG);
    }
    let kind = u16::from_ne_bytes([reply[4], reply[5]]);
    if kind != NLMSG_ERROR {
        return Err(Errno::EBADMSG);
    }
    let code = i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]);
    if code == 0 {
        Ok(())
    } else {
        Err(Errno::from_raw(-code))
    }
}

/// Bring the named interface up.
pub fn set_link_up(name: &str) -> Result<(), Errno> {
    let index = nix::net::if_::if_nametoindex(name)?;
    let socket = socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkRoute,
    )?;
    let request = link_up_request(index, 1);
    sendto(
        socket.as_raw_fd(),
        &request,
        &NetlinkAddr::new(0, 0),
        MsgFlags::empty(),
    )?;
    let mut reply = [0_u8; 256];
    let length = recv(socket.as_raw_fd(), &mut reply, MsgFlags::empty())?;
    parse_ack(&reply[..length])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_a_link_up_request() {
        let message = link_up_request(1, 7);
        assert_eq!(u32::from_ne_bytes(message[0..4].try_into().unwrap()), 32);
        assert_eq!(u16::from_ne_bytes([message[4], message[5]]), RTM_NEWLINK);
        assert_eq!(u16::from_ne_bytes([message[6], message[7]]), 0x5);
        assert_eq!(u32::from_ne_bytes(message[8..12].try_into().unwrap()), 7);
        assert_eq!(message[16], 0, "AF_UNSPEC");
        assert_eq!(i32::from_ne_bytes(message[20..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(message[24..28].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(message[28..32].try_into().unwrap()), 1);
    }

    #[test]
    fn parses_acks() {
        let mut ack = [0_u8; 36];
        ack[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        assert_eq!(parse_ack(&ack), Ok(()));

        ack[16..20].copy_from_slice(&(-1_i32).to_ne_bytes());
        assert_eq!(parse_ack(&ack), Err(Errno::EPERM));

        assert_eq!(parse_ack(&ack[..10]), Err(Errno::EBADMSG));
    }
}
