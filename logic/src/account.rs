//! Tokens and the device key; the sync twin of `rh-node-core::account`. The access token lives only in memory, the
//! refresh token and the key in the `Store`.

use std::sync::Mutex;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rh_tunnel_protocol::NodeKey;

use crate::{
    api::{Api, DeviceRegistration, GatewayConfig},
    store::{Store, DEVICE_KEY, NODE_ID, NODE_NAME, REFRESH_TOKEN},
    Error, Result, PLATFORM,
};

pub struct Account<S, A> {
    store: S,
    api: A,
    /// Also serialises refreshes: two concurrent ones would spend the same rotating refresh token.
    access_token: Mutex<Option<String>>,
}

impl<S: Store, A: Api> Account<S, A> {
    pub fn new(store: S, api: A) -> Self {
        Self {
            store,
            api,
            access_token: Mutex::new(None),
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn api(&self) -> &A {
        &self.api
    }

    pub fn is_signed_in(&self) -> Result<bool> {
        Ok(self.store.get(REFRESH_TOKEN)?.is_some())
    }

    /// Takes a refresh token handed over by the owner (serial `provision`); the next call exchanges it.
    pub fn provision(&self, refresh_token: &str) -> Result<()> {
        let mut cached = self.access_token.lock().unwrap();

        cached.take();
        self.store.set(REFRESH_TOKEN, refresh_token)
    }

    pub fn access_token(&self) -> Result<String> {
        let mut cached = self.access_token.lock().unwrap();

        match cached.as_ref() {
            Some(token) => Ok(token.clone()),
            None => self.refresh_locked(&mut cached),
        }
    }

    /// Drops the current access token and gets a new one; called after the server answered 401.
    pub fn refresh(&self) -> Result<String> {
        let mut cached = self.access_token.lock().unwrap();

        cached.take();
        self.refresh_locked(&mut cached)
    }

    /// Runs an API call with the access token, refreshing once if the server rejects it.
    pub fn authorized<T>(&self, call: impl Fn(&str) -> Result<T>) -> Result<T> {
        match call(&self.access_token()?) {
            Err(Error::SignedOut) => call(&self.refresh()?),
            other => other,
        }
    }

    pub fn gateway_config(&self) -> Result<GatewayConfig> {
        self.authorized(|token| self.api.gateway_config(token))
    }

    /// The remembered node id, registering the device key first if there is none (the same key always maps to the
    /// same node on the server).
    pub fn ensure_device(&self, default_name: &str, app_version: &str) -> Result<String> {
        if let Some(node_id) = self.store.get(NODE_ID)? {
            return Ok(node_id);
        }

        let registration = DeviceRegistration {
            public_key: self.device_key()?.public_key(),
            name: self.store.get(NODE_NAME)?.unwrap_or_else(|| default_name.to_owned()),
            platform: PLATFORM.to_owned(),
            app_version: app_version.to_owned(),
        };
        let device = self.authorized(|token| self.api.register_device(token, &registration))?;

        self.store.set(NODE_ID, &device.id)?;

        Ok(device.id)
    }

    /// The device key, generated and stored on first use.
    pub fn device_key(&self) -> Result<NodeKey> {
        if let Some(encoded) = self.store.get(DEVICE_KEY)? {
            let bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| Error::Store("stored device key is malformed".into()))?;

            return Ok(NodeKey::from_secret_bytes(&bytes));
        }

        let key = NodeKey::generate();

        self.store
            .set(DEVICE_KEY, &URL_SAFE_NO_PAD.encode(key.secret_bytes()))?;

        Ok(key)
    }

    /// Forgets the sign-in locally; the key and node id stay so the same node comes back after a new sign-in.
    pub fn forget_sign_in(&self) -> Result<()> {
        self.access_token.lock().unwrap().take();
        self.store.delete(REFRESH_TOKEN)
    }

    /// Revokes the refresh token on the server (best effort when offline) and wipes every local secret.
    pub fn sign_out(&self) -> Result<()> {
        if let Some(refresh_token) = self.store.get(REFRESH_TOKEN)? {
            let _ = self.api.revoke(&refresh_token);
        }

        self.forget_device()
    }

    /// Forgets the sign-in, the device key and the node id, without a network call: a revoked device has no
    /// use for them.
    pub fn forget_device(&self) -> Result<()> {
        self.forget_sign_in()?;
        self.store.delete(DEVICE_KEY)?;
        self.store.delete(NODE_ID)
    }

    fn refresh_locked(&self, cached: &mut Option<String>) -> Result<String> {
        let refresh_token = self.store.get(REFRESH_TOKEN)?.ok_or(Error::NotProvisioned)?;

        match self.api.refresh(&refresh_token) {
            Ok(tokens) => {
                // The old refresh token is dead the moment the server answered. Persist the new one before the
                // access token is cached or returned, so nothing runs on a token whose successor is not on flash.
                self.store.set(REFRESH_TOKEN, &tokens.refresh_token)?;
                *cached = Some(tokens.access_token.clone());

                Ok(tokens.access_token)
            }
            Err(Error::SignedOut) => {
                // Refresh rejected, the sign-in is lost for good.
                self.store.delete(REFRESH_TOKEN)?;

                Err(Error::SignedOut)
            }
            Err(other) => Err(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use super::*;
    use crate::{
        api::{Device, TokenSet},
        store::MemoryStore,
    };

    /// The API server in memory: rotating refresh token, one valid access token.
    #[derive(Default)]
    struct FakeServer {
        refresh: String,
        access: String,
        refresh_calls: u32,
        config_calls: u32,
        registered_keys: Vec<String>,
        /// Answers 401 to every Bearer call, whatever the token.
        always_401: bool,
    }

    struct FakeApi(Rc<RefCell<FakeServer>>);

    impl Api for FakeApi {
        fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
            let mut server = self.0.borrow_mut();

            if refresh_token != server.refresh {
                return Err(Error::SignedOut);
            }

            server.refresh_calls += 1;
            server.refresh = format!("refresh-{}", server.refresh_calls);
            server.access = format!("access-{}", server.refresh_calls);

            Ok(TokenSet {
                access_token: server.access.clone(),
                refresh_token: server.refresh.clone(),
                expires_in: 900,
            })
        }

        fn gateway_config(&self, access_token: &str) -> Result<GatewayConfig> {
            let mut server = self.0.borrow_mut();

            server.config_calls += 1;

            if server.always_401 || access_token != server.access {
                return Err(Error::SignedOut);
            }

            Ok(GatewayConfig {
                gateway_url: "wss://gateway.example.com".into(),
                min_version: None,
                account: None,
            })
        }

        fn register_device(&self, access_token: &str, registration: &DeviceRegistration) -> Result<Device> {
            let mut server = self.0.borrow_mut();

            if access_token != server.access {
                return Err(Error::SignedOut);
            }

            server.registered_keys.push(registration.public_key.clone());

            Ok(Device {
                id: "node-1".into(),
                name: registration.name.clone(),
                status: "active".into(),
            })
        }

        fn revoke(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    type Fixture = (
        Account<Arc<MemoryStore>, FakeApi>,
        Arc<MemoryStore>,
        Rc<RefCell<FakeServer>>,
    );

    fn account(refresh: &str) -> Fixture {
        let server = Rc::new(RefCell::new(FakeServer {
            refresh: refresh.into(),
            ..FakeServer::default()
        }));
        let store = Arc::new(MemoryStore::default());
        let account = Account::new(store.clone(), FakeApi(server.clone()));

        account.provision(refresh).unwrap();

        (account, store, server)
    }

    /// The rotated refresh token is on flash before the access token is returned; if the commit fails the
    /// access token is not handed out at all.
    #[test]
    fn rotated_refresh_token_is_stored_before_the_access_token_is_used() {
        let (account, store, server) = account("refresh-0");

        assert_eq!(account.access_token().unwrap(), "access-1");
        assert_eq!(store.get(REFRESH_TOKEN).unwrap().as_deref(), Some("refresh-1"));

        // Power returns after the rotation: a new account on the same flash still has a working sign-in.
        let rebooted = Account::new(store.clone(), FakeApi(server.clone()));
        assert_eq!(rebooted.access_token().unwrap(), "access-2");

        *store.fail_writes.lock().unwrap() = true;
        let unsaved = Account::new(store.clone(), FakeApi(server.clone()));
        assert!(
            matches!(unsaved.gateway_config(), Err(Error::Store(_))),
            "no API call on an unsaved rotation"
        );
        assert_eq!(server.borrow().config_calls, 0);
    }

    /// A 401 costs exactly one refresh and one retry; a second 401 is returned, not looped on.
    #[test]
    fn unauthorized_call_refreshes_once_and_retries() {
        let (account, _, server) = account("refresh-0");

        account.gateway_config().unwrap();
        assert_eq!((server.borrow().refresh_calls, server.borrow().config_calls), (1, 1));

        server.borrow_mut().access = "revoked-on-server".into();
        account.gateway_config().unwrap();
        assert_eq!((server.borrow().refresh_calls, server.borrow().config_calls), (2, 3));

        server.borrow_mut().always_401 = true;
        assert_eq!(account.gateway_config().unwrap_err(), Error::SignedOut);
        assert_eq!((server.borrow().refresh_calls, server.borrow().config_calls), (3, 5));
    }

    /// A refresh the server rejects (400/401) ends the sign-in and erases the tokens, but keeps the key.
    #[test]
    fn rejected_refresh_erases_tokens() {
        let (account, store, server) = account("refresh-0");

        account.ensure_device("NerdMiner-0001", "0.1.0").unwrap();
        server.borrow_mut().refresh = "another-token".into();

        assert_eq!(account.refresh().unwrap_err(), Error::SignedOut);
        assert_eq!(store.get(REFRESH_TOKEN).unwrap(), None);
        assert!(!account.is_signed_in().unwrap());
        assert_eq!(account.access_token().unwrap_err(), Error::NotProvisioned);
        assert!(store.get(DEVICE_KEY).unwrap().is_some());
    }

    /// The same device key and node id come back after a reboot, so the device registers exactly once.
    #[test]
    fn device_registers_once_with_the_stored_key() {
        let (account, store, server) = account("refresh-0");

        assert_eq!(account.ensure_device("NerdMiner-0001", "0.1.0").unwrap(), "node-1");

        let rebooted = Account::new(store, FakeApi(server.clone()));
        assert_eq!(rebooted.ensure_device("NerdMiner-0001", "0.1.0").unwrap(), "node-1");

        let registered = server.borrow().registered_keys.clone();
        assert_eq!(registered, vec![rebooted.device_key().unwrap().public_key()]);
    }
}
