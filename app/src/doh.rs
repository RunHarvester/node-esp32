//! DoH requests on a thread of their own. A TLS handshake does not fit the 12 KB stacks of tokio's blocking pool
//! (the update job needs 16 KB for its HTTPS), and no thread may be spawned under load (see `docs/ESP32.md`), so the
//! thread starts at boot, like the screen thread, with its stack in PSRAM, and serves one request at a time.

use std::{
    io,
    sync::mpsc::{self, Sender},
    thread,
};

use esp_idf_svc::sys;
use rh_fw_logic::api::{Request, Response, Transport};

use crate::http::EspTransport;

const STACK_BYTES: usize = 16 * 1024;

type Job = (Request, Sender<Result<Response, String>>);

pub struct DohThread {
    jobs: Sender<Job>,
}

impl DohThread {
    pub fn start() -> io::Result<Self> {
        let (jobs, inbox) = mpsc::channel::<Job>();

        // The next thread this one creates gets its stack from PSRAM and runs next to the runtime thread; the setting is
        // taken back right after (as in `screen.rs`).
        // SAFETY: plain pthread configuration calls for the calling thread.
        unsafe {
            let mut config = sys::esp_pthread_get_default_config();

            config.pin_to_core = esp_idf_svc::hal::cpu::core() as i32;
            config.thread_name = c"doh".as_ptr();
            config.prio = 1;
            config.stack_alloc_caps = sys::MALLOC_CAP_SPIRAM | sys::MALLOC_CAP_8BIT;
            sys::esp_pthread_set_cfg(&config);
        }

        let spawned = thread::Builder::new().stack_size(STACK_BYTES).spawn(move || {
            for (request, reply) in inbox {
                let _ = reply.send(EspTransport.send(&request));
            }
        });

        // SAFETY: back to the default configuration for every other thread.
        unsafe {
            sys::esp_pthread_set_cfg(&sys::esp_pthread_get_default_config());
        }

        spawned.map(|_| Self { jobs })
    }
}

impl Transport for DohThread {
    fn send(&self, request: &Request) -> Result<Response, String> {
        let (reply, answer) = mpsc::channel();
        let job = Request {
            timeout: request.timeout,
            method: request.method,
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
        };

        self.jobs
            .send((job, reply))
            .map_err(|_| "the DoH thread is gone".to_owned())?;

        answer.recv().map_err(|_| "the DoH thread is gone".to_owned())?
    }
}
