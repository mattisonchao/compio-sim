//! Socket options and addresses on a simulated socket: `setsockopt`,
//! `getsockopt`, `getsockname` and `getpeername`.

use compio::driver::sim::SimWorld;
use libc::{c_int, c_void, sockaddr, socklen_t};

use super::{c_result, simulated_socket, write_sockaddr};
use crate::interpose::real;

/// `setsockopt(2)`. On a simulated socket the option goes to the world, as
/// compio-net's own option setters do, so code that sets options through
/// `socket2` on compio's fd works in a simulation.
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    value: *const c_void,
    len: socklen_t,
) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        if (level, name) == (libc::SOL_SOCKET, libc::SO_ATTACH_REUSEPORT_CBPF) {
            // SAFETY: the caller passes `len` readable bytes at `value`.
            let insns = unsafe { read_program(value, len) }?;
            return world.attach_reuseport_program(h, insns);
        }
        let value = if value.is_null() || len == 0 {
            &[][..]
        } else {
            // SAFETY: the caller passes `len` readable bytes at `value`.
            unsafe { std::slice::from_raw_parts(value.cast::<u8>(), len as usize) }
        };
        world.setsockopt(h, level, name, value)
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"setsockopt"
            as unsafe extern "C" fn(c_int, c_int, c_int, *const c_void, socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, level, name, value, len) }
}

/// The instructions of the `struct sock_fprog` at `value`, as
/// `SO_ATTACH_REUSEPORT_CBPF` takes it.
///
/// # Safety
///
/// `value` must be valid for `len` bytes of reads, and the program's filter
/// pointer for its length of instructions, as for the kernel.
unsafe fn read_program(
    value: *const c_void,
    len: socklen_t,
) -> std::io::Result<Vec<crate::world::bpf::Insn>> {
    let fault = || std::io::Error::from_raw_os_error(libc::EFAULT);
    if (len as usize) < size_of::<libc::sock_fprog>() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    if value.is_null() {
        return Err(fault());
    }
    // SAFETY: `value` holds a `sock_fprog`, which may be unaligned.
    let program = unsafe { value.cast::<libc::sock_fprog>().read_unaligned() };
    let count = usize::from(program.len);
    if count > 0 && program.filter.is_null() {
        return Err(fault());
    }
    Ok((0..count)
        .map(|i| {
            // SAFETY: the filter holds `count` instructions.
            let f = unsafe { program.filter.add(i).read_unaligned() };
            crate::world::bpf::Insn {
                code: f.code,
                jt: f.jt,
                jf: f.jf,
                k: f.k,
            }
        })
        .collect())
}

/// `getsockopt(2)`. On a simulated socket the world answers; see
/// [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    value: *mut c_void,
    len: *mut socklen_t,
) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        if len.is_null() {
            return Err(std::io::Error::from_raw_os_error(libc::EFAULT));
        }
        // SAFETY: the caller passes a valid `len`.
        let room = unsafe { *len } as usize;
        let buf = if value.is_null() || room == 0 {
            &mut [][..]
        } else {
            // SAFETY: the caller passes `*len` writable bytes at `value`.
            unsafe { std::slice::from_raw_parts_mut(value.cast::<u8>(), room) }
        };
        let n = world.getsockopt(h, level, name, buf)?;
        // SAFETY: as above.
        unsafe { *len = n as socklen_t };
        Ok(())
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getsockopt"
            as unsafe extern "C" fn(c_int, c_int, c_int, *mut c_void, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, level, name, value, len) }
}

/// `getsockname(2)`. On a simulated socket the world answers with its local
/// address; see [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getsockname(fd: c_int, addr: *mut sockaddr, len: *mut socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        let local = world.local_addr(h)?;
        // SAFETY: the caller passes valid `addr` and `len`.
        unsafe { write_sockaddr(&local, addr, len) }
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getsockname" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}

/// `getpeername(2)`. On a simulated socket the world answers with its peer's
/// address, or `ENOTCONN`; see [`setsockopt`].
///
/// # Safety
///
/// As for libc's function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpeername(fd: c_int, addr: *mut sockaddr, len: *mut socklen_t) -> c_int {
    let simulated = simulated_socket(fd, |world, h| {
        let peer = world.peer_addr(h)?;
        // SAFETY: the caller passes valid `addr` and `len`.
        unsafe { write_sockaddr(&peer, addr, len) }
    });
    if let Some(result) = simulated {
        return c_result(result);
    }
    let real = real!(
        c"getpeername" as unsafe extern "C" fn(c_int, *mut sockaddr, *mut socklen_t) -> c_int
    );
    // SAFETY: forwarded unchanged.
    unsafe { real(fd, addr, len) }
}
