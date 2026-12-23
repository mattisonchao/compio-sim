//! Conformance tests grouped by area. See the crate docs.
//!
//! The tests pin Linux kernel behaviour, which the simulator models, so they
//! build only on Linux. Other kernels differ in places, for example when
//! unlinking a directory or writing at an offset to an `O_APPEND` file.

#![cfg(target_os = "linux")]

mod address_checks;
mod blocked_ops;
mod close_releases;
mod connect_names;
mod dir_lock;
mod dir_permissions;
mod disk_space;
mod dns;
mod dup;
mod file_privileges;
mod fs;
mod fs_append;
mod fs_direct;
mod fs_inodes;
mod fs_links;
mod fs_names;
mod fs_open;
mod fs_paths;
mod fs_times;
mod host_name;
mod ipv6_scopes;
mod libc_msg;
mod libc_sockets;
mod mapped_bind;
mod routes;
mod socket_buffers;
mod socket_defaults;
mod socket_edges;
mod socket_errors;
mod socket_fd_calls;
mod socket_flags;
mod socket_levels;
mod socket_values;
mod socket_waiters;
mod tcp;
mod tcp_info;
mod tcp_self_connect;
mod tcp_shutdowns;
mod udp;
mod udp_sends;
mod unix;
mod unix_files;
mod unix_names;
mod unix_paths;
mod unix_rules;
mod unix_shutdown;
mod users;
