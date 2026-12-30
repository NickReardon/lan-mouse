use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    rc::Rc,
};

use lan_mouse_ipc::{ClientConfig, ClientHandle, ClientState, Position};

use crate::config::ConfigClient;

/// Where and to whom an outgoing connection is made. A handshake result is
/// only applied to a client whose target is unchanged when the handshake
/// completes: in the meantime the client may have been edited or removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectTarget {
    pub(crate) hostname: Option<String>,
    pub(crate) ips: HashSet<IpAddr>,
    pub(crate) port: u16,
    pub(crate) fingerprint: Option<String>,
}

#[derive(Clone, Default)]
pub struct ClientManager {
    clients: Rc<RefCell<BTreeMap<ClientHandle, (ClientConfig, ClientState)>>>,
    /// Handles are never reused: connections and dns requests of a removed client
    /// may outlive it and would otherwise be attributed to a new one.
    next_handle: Rc<Cell<ClientHandle>>,
}

impl ClientManager {
    /// get all clients
    pub fn clients(&self) -> Vec<(ClientConfig, ClientState)> {
        self.clients.borrow().values().cloned().collect::<Vec<_>>()
    }

    pub fn add_with_config(&self, config_client: ConfigClient) -> ClientHandle {
        let config = ClientConfig {
            hostname: config_client.hostname,
            fix_ips: config_client.ips.into_iter().collect(),
            port: config_client.port,
            pos: config_client.pos,
            cmd: config_client.enter_hook,
            leave_cmd: config_client.leave_hook,
            fingerprint: config_client.fingerprint,
        };
        let state = ClientState {
            active: config_client.active,
            ips: HashSet::from_iter(config.fix_ips.iter().cloned()),
            ..Default::default()
        };
        let handle = self.add_client();
        self.set_config(handle, config);
        self.set_state(handle, state);
        handle
    }

    /// add a new client to this manager
    pub fn add_client(&self) -> ClientHandle {
        let handle = self.next_handle.get();
        self.next_handle.set(handle + 1);
        self.clients.borrow_mut().insert(handle, Default::default());
        handle
    }

    /// set the config of the given client
    pub fn set_config(&self, handle: ClientHandle, config: ClientConfig) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            *c = config;
        }
    }

    /// set the state of the given client
    pub fn set_state(&self, handle: ClientHandle, state: ClientState) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            *s = state;
        }
    }

    /// activate the given client
    /// returns, whether the client was activated
    pub fn activate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(&handle) {
            Some((_, s)) if !s.active => {
                s.active = true;
                true
            }
            _ => false,
        }
    }

    /// deactivate the given client
    /// returns, whether the client was deactivated
    pub fn deactivate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(&handle) {
            Some((_, s)) if s.active => {
                s.active = false;
                true
            }
            _ => false,
        }
    }

    /// find a client by its address
    pub fn get_client(&self, addr: SocketAddr) -> Option<ClientHandle> {
        // since there shouldn't be more than a handful of clients at any given
        // time this is likely faster than using a HashMap
        self.clients.borrow().iter().find_map(|(k, (_, s))| {
            if s.active && s.ips.contains(&addr.ip()) {
                Some(*k)
            } else {
                None
            }
        })
    }

    /// get the client at the given position
    pub fn client_at(&self, pos: Position) -> Option<ClientHandle> {
        self.clients.borrow().iter().find_map(|(k, (c, s))| {
            if s.active && c.pos == pos {
                Some(*k)
            } else {
                None
            }
        })
    }

    pub(crate) fn get_hostname(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow_mut()
            .get_mut(&handle)
            .and_then(|(c, _)| c.hostname.clone())
    }

    /// get the position of the corresponding client
    pub(crate) fn get_pos(&self, handle: ClientHandle) -> Option<Position> {
        self.clients.borrow().get(&handle).map(|(c, _)| c.pos)
    }

    /// remove a client from the list
    pub fn remove_client(&self, client: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow_mut().remove(&client)
    }

    /// whether the client exists, i.e. has not been removed
    pub(crate) fn contains(&self, handle: ClientHandle) -> bool {
        self.clients.borrow().contains_key(&handle)
    }

    /// get the config & state of the given client
    pub fn get_state(&self, handle: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow().get(&handle).cloned()
    }

    /// get the current config & state of all clients
    pub fn get_client_states(&self) -> Vec<(ClientHandle, ClientConfig, ClientState)> {
        self.clients
            .borrow()
            .iter()
            .map(|(k, v)| (*k, v.0.clone(), v.1.clone()))
            .collect()
    }

    /// update the fix ips of the client
    pub fn set_fix_ips(&self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            c.fix_ips = fix_ips
        }
        self.update_ips(handle);
    }

    /// update the dns-ips of the client
    pub fn set_dns_ips(&self, handle: ClientHandle, dns_ips: Vec<IpAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.dns_ips = dns_ips
        }
        self.update_ips(handle);
    }

    fn update_ips(&self, handle: ClientHandle) {
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.ips = c
                .fix_ips
                .iter()
                .cloned()
                .chain(s.dns_ips.iter().cloned())
                .collect::<HashSet<_>>();
        }
    }

    /// update the hostname of the given client
    /// this automatically clears the active ip address and ips from dns
    pub fn set_hostname(&self, handle: ClientHandle, hostname: Option<String>) -> bool {
        let mut clients = self.clients.borrow_mut();
        let Some((c, s)) = clients.get_mut(&handle) else {
            return false;
        };

        // hostname changed
        if c.hostname != hostname {
            c.hostname = hostname;
            s.active_addr = None;
            s.dns_ips.clear();
            drop(clients);
            self.update_ips(handle);
            true
        } else {
            false
        }
    }

    /// update the port of the client
    pub(crate) fn set_port(&self, handle: ClientHandle, port: u16) {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, s)) if c.port != port => {
                c.port = port;
                s.active_addr = s.active_addr.map(|a| SocketAddr::new(a.ip(), port));
            }
            _ => {}
        };
    }

    /// update the position of the client
    /// returns true, if a change in capture position is required (pos changed & client is active)
    pub(crate) fn set_pos(&self, handle: ClientHandle, pos: Position) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, s)) if c.pos != pos => {
                log::info!("update pos {handle} {} -> {}", c.pos, pos);
                c.pos = pos;
                s.active
            }
            _ => false,
        }
    }

    /// update the positions of several clients
    /// returns the clients that require a change in capture position, each once
    pub(crate) fn set_positions(
        &self,
        positions: Vec<(ClientHandle, Position)>,
    ) -> Vec<ClientHandle> {
        let mut moved = vec![];
        for (handle, pos) in positions {
            if self.set_pos(handle, pos) && !moved.contains(&handle) {
                moved.push(handle);
            }
        }
        moved
    }

    /// update the enter hook command of the client
    pub(crate) fn set_enter_hook(&self, handle: ClientHandle, enter_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.cmd = enter_hook;
        }
    }

    /// update the leave hook command of the client
    pub(crate) fn set_leave_hook(&self, handle: ClientHandle, leave_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.leave_cmd = leave_hook;
        }
    }

    /// snapshot of what an outgoing connection to the client is made for
    pub(crate) fn connect_target(&self, handle: ClientHandle) -> Option<ConnectTarget> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(c, s)| ConnectTarget {
                hostname: c.hostname.clone(),
                ips: s.ips.clone(),
                port: c.port,
                fingerprint: c.fingerprint.clone(),
            })
    }

    /// whether a connection established with `fingerprint` still satisfies
    /// the client's pin; true if the client is unpinned
    pub(crate) fn fingerprint_matches(&self, handle: ClientHandle, fingerprint: &str) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.fingerprint.as_deref())
            .is_none_or(|pinned| pinned == fingerprint)
    }

    /// set or clear the pinned certificate fingerprint of the client
    /// returns true, if the pin changed
    pub(crate) fn set_fingerprint(
        &self,
        handle: ClientHandle,
        fingerprint: Option<String>,
    ) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, _)) if c.fingerprint != fingerprint => {
                c.fingerprint = fingerprint;
                true
            }
            _ => false,
        }
    }

    /// pin the certificate fingerprint of the client unless a pin
    /// already exists (trust on first use)
    /// returns true, if the fingerprint was pinned
    pub(crate) fn pin_fingerprint(&self, handle: ClientHandle, fingerprint: &str) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, _)) if c.fingerprint.is_none() => {
                c.fingerprint = Some(fingerprint.to_string());
                true
            }
            _ => false,
        }
    }

    /// set resolving status of the client
    pub(crate) fn set_resolving(&self, handle: ClientHandle, status: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.resolving = status;
        }
    }

    /// get the enter hook command
    pub(crate) fn get_enter_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.cmd.clone())
    }

    /// get the leave hook command
    pub(crate) fn get_leave_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.leave_cmd.clone())
    }

    /// returns all clients that are currently registered
    pub(crate) fn registered_clients(&self) -> Vec<ClientHandle> {
        self.clients.borrow().keys().copied().collect()
    }

    /// returns all clients that are currently active
    pub(crate) fn active_clients(&self) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.active)
            .map(|(h, _)| *h)
            .collect()
    }

    pub(crate) fn set_active_addr(&self, handle: ClientHandle, addr: Option<SocketAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.active_addr = addr;
        }
    }

    pub(crate) fn set_alive(&self, handle: ClientHandle, alive: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.alive = alive;
        }
    }

    pub(crate) fn set_peer_commit(&self, handle: ClientHandle, commit: Option<[u8; 8]>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.peer_commit = commit;
        }
    }

    pub(crate) fn active_addr(&self, handle: ClientHandle) -> Option<SocketAddr> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(_, s)| s.active_addr)
    }

    pub(crate) fn alive(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(_, s)| s.alive)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(manager: &ClientManager, pos: Position, active: bool) -> ClientHandle {
        let handle = manager.add_client();
        manager.set_pos(handle, pos);
        if active {
            manager.activate_client(handle);
        }
        handle
    }

    #[test]
    fn set_positions_exchanges_active_clients() {
        let manager = ClientManager::default();
        let a = client(&manager, Position::Left, true);
        let b = client(&manager, Position::Right, true);
        let moved = manager.set_positions(vec![(b, Position::Left), (a, Position::Right)]);
        assert_eq!(moved, [b, a]);
        assert_eq!(manager.client_at(Position::Left), Some(b));
        assert_eq!(manager.client_at(Position::Right), Some(a));
    }

    #[test]
    fn set_positions_only_reports_clients_that_need_a_new_capture() {
        let manager = ClientManager::default();
        let active = client(&manager, Position::Left, true);
        let inactive = client(&manager, Position::Right, false);
        let unknown = inactive + 1;
        let moved = manager.set_positions(vec![
            (inactive, Position::Top),
            (unknown, Position::Bottom),
            (active, Position::Left),
        ]);
        assert!(moved.is_empty());
        assert_eq!(manager.get_pos(inactive), Some(Position::Top));
    }
}
