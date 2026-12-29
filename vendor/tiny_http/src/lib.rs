//! # Simple usage
//!
//! ## Creating the server
//!
//! The easiest way to create a server is to call `Server::http()`.
//!
//! The `http()` function returns an `IoResult<Server>` which will return an error
//! in the case where the server creation fails (for example if the listening port is already
//! occupied).
//!
//! ```no_run
//! let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! ```
//!
//! A newly-created `Server` will immediately start listening for incoming connections and HTTP
//! requests.
//!
//! ## Receiving requests
//!
//! Calling `server.recv()` will block until the next request is available.
//! This function returns an `IoResult<Request>`, so you need to handle the possible errors.
//!
//! ```no_run
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//!
//! loop {
//!     // blocks until the next request is received
//!     let request = match server.recv() {
//!         Ok(rq) => rq,
//!         Err(e) => { println!("error: {}", e); break }
//!     };
//!
//!     // do something with the request
//!     // ...
//! }
//! ```
//!
//! In a real-case scenario, you will probably want to spawn multiple worker tasks and call
//! `server.recv()` on all of them. Like this:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use std::thread;
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! let server = Arc::new(server);
//! let mut guards = Vec::with_capacity(4);
//!
//! for _ in (0 .. 4) {
//!     let server = server.clone();
//!
//!     let guard = thread::spawn(move || {
//!         loop {
//!             let rq = server.recv().unwrap();
//!
//!             // ...
//!         }
//!     });
//!
//!     guards.push(guard);
//! }
//! ```
//!
//! If you don't want to block, you can call `server.try_recv()` instead.
//!
//! ## Handling requests
//!
//! The `Request` object returned by `server.recv()` contains informations about the client's request.
//! The most useful methods are probably `request.method()` and `request.url()` which return
//! the requested method (`GET`, `POST`, etc.) and url.
//!
//! To handle a request, you need to create a `Response` object. See the docs of this object for
//! more infos. Here is an example of creating a `Response` from a file:
//!
//! ```no_run
//! # use std::fs::File;
//! # use std::path::Path;
//! let response = tiny_http::Response::from_file(File::open(&Path::new("image.png")).unwrap());
//! ```
//!
//! All that remains to do is call `request.respond()`:
//!
//! ```no_run
//! # use std::fs::File;
//! # use std::path::Path;
//! # let server = tiny_http::Server::http("0.0.0.0:0").unwrap();
//! # let request = server.recv().unwrap();
//! # let response = tiny_http::Response::from_file(File::open(&Path::new("image.png")).unwrap());
//! let _ = request.respond(response);
//! ```
#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]
#![allow(clippy::match_like_matches_macro)]

#[cfg(feature = "ssl-rustls")]
use zeroize::Zeroizing;

use std::error::Error;
use std::io::Error as IoError;
use std::io::ErrorKind as IoErrorKind;
use std::io::Result as IoResult;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use client::ClientConnection;
use connection::Connection;
use util::MessagesQueue;

pub use common::{HTTPVersion, Header, HeaderField, Method, StatusCode};
pub use connection::{ConfigListenAddr, ListenAddr, Listener};
pub use request::{ReadWrite, Request};
pub use response::{Response, ResponseBox};
pub use test::TestRequest;

mod client;
mod common;
mod connection;
mod log;
mod request;
mod response;
mod ssl;
mod test;
mod util;

/// The main class of this library.
///
/// Destroying this object will immediately close the listening socket and the reading
///  part of all the client's connections. Requests that have already been returned by
///  the `recv()` function will not close and the responses will be transferred to the client.
pub struct Server {
    // should be false as long as the server exists
    // when set to true, all the subtasks will close within a few hundreds ms
    close: Arc<AtomicBool>,

    // queue for messages received by child threads
    messages: Arc<MessagesQueue<Message>>,

    // result of TcpListener::local_addr()
    listening_addr: ListenAddr,
}

enum Message {
    Error(IoError),
    NewRequest(Request),
}

impl From<IoError> for Message {
    fn from(e: IoError) -> Message {
        Message::Error(e)
    }
}

impl From<Request> for Message {
    fn from(rq: Request) -> Message {
        Message::NewRequest(rq)
    }
}

pub struct IncomingRequests<'a> {
    server: &'a Server,
}

/// Represents the parameters required to create a server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The addresses to try to listen to.
    pub addr: ConfigListenAddr,

    /// If `Some`, then the server will use SSL to encode the communications.
    pub ssl: Option<SslConfig>,

    /// Tuning for the internal worker thread pool that dispatches accepted connections.
    /// Defaults to [`PoolConfig::default()`] when built via `..Default::default()`,
    /// `Server::http`, `Server::https` or `Server::http_unix`.
    pub pool: PoolConfig,

    /// How long a new connection may take to complete its TLS handshake before it is
    /// dropped. `None` disables the timeout. Only used when `ssl` is set.
    /// Defaults to [`DEFAULT_TLS_HANDSHAKE_TIMEOUT`].
    ///
    /// The handshake runs on a worker thread of the pool, so a peer that connects and
    /// stays silent holds one worker for at most this long.
    pub tls_handshake_timeout: Option<Duration>,
}

/// Default value of [`ServerConfig::tls_handshake_timeout`].
pub const DEFAULT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            // Never bound as-is: `addr` is always overwritten by callers that use
            // `..Default::default()`, so an empty address list is a harmless placeholder.
            addr: ConfigListenAddr::IP(Vec::new()),
            ssl: None,
            pool: PoolConfig::default(),
            tls_handshake_timeout: Some(DEFAULT_TLS_HANDSHAKE_TIMEOUT),
        }
    }
}

/// Configuration of the server for SSL.
#[derive(Debug, Clone)]
pub struct SslConfig {
    /// Contains the public certificate to send to clients.
    pub certificate: Vec<u8>,
    /// Contains the ultra-secret private key used to decode communications.
    pub private_key: Vec<u8>,
}

/// Tuning parameters for the internal worker thread pool that dispatches accepted
/// connections.
#[derive(Debug, Clone, Copy)]
pub struct PoolConfig {
    /// Minimum number of worker threads kept alive even when idle.
    pub min_threads: usize,
    /// Maximum number of worker threads that can be spawned to handle connections.
    /// Once reached, further connections are queued instead of spawning new threads.
    pub max_threads: usize,
    /// Maximum number of tasks that can be queued once `max_threads` is reached.
    /// Once reached, new connections are dropped rather than queued without bound.
    pub max_queue: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        PoolConfig {
            min_threads: 4,
            max_threads: 64,
            max_queue: 256,
        }
    }
}

impl Server {
    /// Shortcut for a simple server on a specific address.
    #[inline]
    pub fn http<A>(addr: A) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        Server::http_with_pool(addr, PoolConfig::default())
    }

    /// Same as [`Server::http`], but also allows tuning the internal worker thread pool.
    #[inline]
    pub fn http_with_pool<A>(
        addr: A,
        pool_config: PoolConfig,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        Server::new(ServerConfig {
            addr: ConfigListenAddr::from_socket_addrs(addr)?,
            ssl: None,
            pool: pool_config,
            ..Default::default()
        })
    }

    /// Shortcut for an HTTPS server on a specific address.
    #[cfg(feature = "ssl-rustls")]
    #[inline]
    pub fn https<A>(
        addr: A,
        config: SslConfig,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        Server::https_with_pool(addr, config, PoolConfig::default())
    }

    /// Same as [`Server::https`], but also allows tuning the internal worker thread pool.
    #[cfg(feature = "ssl-rustls")]
    #[inline]
    pub fn https_with_pool<A>(
        addr: A,
        config: SslConfig,
        pool_config: PoolConfig,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>>
    where
        A: ToSocketAddrs,
    {
        Server::new(ServerConfig {
            addr: ConfigListenAddr::from_socket_addrs(addr)?,
            ssl: Some(config),
            pool: pool_config,
            ..Default::default()
        })
    }

    #[cfg(unix)]
    #[inline]
    /// Shortcut for a UNIX socket server at a specific path
    pub fn http_unix(
        path: &std::path::Path,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        Server::http_unix_with_pool(path, PoolConfig::default())
    }

    #[cfg(unix)]
    #[inline]
    /// Same as [`Server::http_unix`], but also allows tuning the internal worker thread pool.
    pub fn http_unix_with_pool(
        path: &std::path::Path,
        pool_config: PoolConfig,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        Server::new(ServerConfig {
            addr: ConfigListenAddr::unix_from_path(path),
            ssl: None,
            pool: pool_config,
            ..Default::default()
        })
    }

    /// Builds a new server that listens on the specified address.
    pub fn new(config: ServerConfig) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        let listener = config.addr.bind()?;
        Self::from_listener_with_options(
            listener,
            config.ssl,
            config.pool,
            config.tls_handshake_timeout,
        )
    }

    /// Builds a new server using the specified TCP listener.
    ///
    /// This is useful if you've constructed TcpListener using some less usual method
    /// such as from systemd. For other cases, you probably want the `new()` function.
    ///
    /// Uses the default [`PoolConfig`] for the internal worker thread pool; use
    /// [`Server::from_listener_with_pool`] to customize it.
    pub fn from_listener<L: Into<Listener>>(
        listener: L,
        ssl_config: Option<SslConfig>,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        Self::from_listener_with_pool(listener, ssl_config, PoolConfig::default())
    }

    /// Same as [`Server::from_listener`], but also allows tuning the internal worker
    /// thread pool that dispatches accepted connections.
    pub fn from_listener_with_pool<L: Into<Listener>>(
        listener: L,
        ssl_config: Option<SslConfig>,
        pool_config: PoolConfig,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        Self::from_listener_with_options(
            listener,
            ssl_config,
            pool_config,
            Some(DEFAULT_TLS_HANDSHAKE_TIMEOUT),
        )
    }

    /// Same as [`Server::from_listener_with_pool`], but also allows setting the TLS
    /// handshake timeout (see [`ServerConfig::tls_handshake_timeout`]).
    pub fn from_listener_with_options<L: Into<Listener>>(
        listener: L,
        ssl_config: Option<SslConfig>,
        pool_config: PoolConfig,
        tls_handshake_timeout: Option<Duration>,
    ) -> Result<Server, Box<dyn Error + Send + Sync + 'static>> {
        let listener = listener.into();
        // building the "close" variable
        let close_trigger = Arc::new(AtomicBool::new(false));

        // building the TcpListener
        let (server, local_addr) = {
            let local_addr = listener.local_addr()?;
            log::debug!("Server listening on {}", local_addr);
            (listener, local_addr)
        };

        // building the SSL capabilities
        #[cfg(not(feature = "ssl-rustls"))]
        type SslContext = ();
        #[cfg(feature = "ssl-rustls")]
        type SslContext = crate::ssl::SslContextImpl;
        let ssl: Option<SslContext> = {
            match ssl_config {
                #[cfg(feature = "ssl-rustls")]
                Some(config) => Some(SslContext::from_pem(
                    config.certificate,
                    Zeroizing::new(config.private_key),
                )?),
                #[cfg(not(feature = "ssl-rustls"))]
                Some(_) => return Err(
                    "Building a server with SSL requires enabling the `ssl` feature in tiny-http"
                        .into(),
                ),
                None => None,
            }
        };

        // creating a task where server.accept() is continuously called
        // and ClientConnection objects are pushed in the messages queue
        let messages = MessagesQueue::with_capacity(8);

        let inside_close_trigger = close_trigger.clone();
        let inside_messages = messages.clone();
        // shared with the per-connection tasks, which perform the TLS handshake
        let ssl = ssl.map(Arc::new);
        #[cfg(not(feature = "ssl-rustls"))]
        let _ = tls_handshake_timeout;
        thread::spawn(move || {
            // a tasks pool is used to dispatch the connections into threads
            let tasks_pool = util::TaskPool::new(
                pool_config.min_threads,
                pool_config.max_threads,
                pool_config.max_queue,
            );

            log::debug!("Running accept thread");
            while !inside_close_trigger.load(Relaxed) {
                match server.accept() {
                    Ok((sock, _)) => {
                        let messages = inside_messages.clone();
                        let ssl = ssl.clone();
                        let mut sock = Some(sock);
                        let accepted = tasks_pool.spawn(Box::new(move || {
                            let sock = match sock.take() {
                                Some(sock) => sock,
                                None => return,
                            };

                            use util::RefinedTcpStream;
                            let (read_closable, write_closable) = match ssl.as_deref() {
                                None => RefinedTcpStream::new(sock),
                                #[cfg(feature = "ssl-rustls")]
                                Some(ssl) => {
                                    // The handshake blocks until the peer speaks, so it must
                                    // not run in the accept thread: a peer that connects and
                                    // stays silent would stop the server from accepting anyone
                                    // else. The timeout keeps such a peer from holding this
                                    // worker forever.
                                    let timeouts = match sock.try_clone() {
                                        Ok(timeouts) => timeouts,
                                        Err(_) => return,
                                    };
                                    if timeouts.set_timeouts(tls_handshake_timeout).is_err() {
                                        return;
                                    }

                                    // if an error occurs, we just close the socket
                                    let sock = match ssl.accept(sock) {
                                        Ok(s) => s,
                                        Err(_) => return,
                                    };

                                    // established connections keep their previous behaviour
                                    if timeouts.set_timeouts(None).is_err() {
                                        return;
                                    }

                                    RefinedTcpStream::new(sock)
                                }
                                #[cfg(not(feature = "ssl-rustls"))]
                                Some(_ssl) => unreachable!(),
                            };

                            let mut tx = write_closable.clone();
                            let mut rx = read_closable.clone();
                            let client = ClientConnection::new(write_closable, read_closable);

                            // Synchronization is needed for HTTPS requests to avoid a
                            // deadlock on the single shared read/write stream.
                            let secure = client.secure();
                            let (sender, receiver) = mpsc::channel();
                            let mut pending_responses = 0usize;
                            for rq in client {
                                messages.push(rq.with_notify_sender(sender.clone()).into());
                                pending_responses += 1;
                                if secure {
                                    receiver.recv().unwrap();
                                    pending_responses -= 1;
                                }
                            }
                            // Ensure every response, including the last one, has actually
                            // been written before forcing the connection closed below.
                            for _ in 0..pending_responses {
                                receiver.recv().unwrap();
                            }
                            rx.force_close_read();
                            tx.force_close_write();
                        }));

                        if !accepted {
                            log::warn!("Task pool saturated, dropping connection");
                        }
                    }

                    Err(e) => {
                        if e.kind() == IoErrorKind::ConnectionAborted {
                            // A non-fatal error.  Log it, and try to accept
                            // a new connection.
                            log::warn!("Error accepting new client: {}", e);
                        } else {
                            log::error!("Error accepting new client: {}", e);
                            inside_messages.push(e.into());
                            break;
                        }
                    }
                }
            }
            log::debug!("Terminating accept thread");
        });

        // result
        Ok(Server {
            messages,
            close: close_trigger,
            listening_addr: local_addr,
        })
    }

    /// Returns an iterator for all the incoming requests.
    ///
    /// The iterator will return `None` if the server socket is shutdown.
    #[inline]
    pub fn incoming_requests(&self) -> IncomingRequests<'_> {
        IncomingRequests { server: self }
    }

    /// Returns the address the server is listening to.
    #[inline]
    pub fn server_addr(&self) -> ListenAddr {
        self.listening_addr.clone()
    }

    /// Returns the number of clients currently connected to the server.
    pub fn num_connections(&self) -> usize {
        unimplemented!()
        //self.requests_receiver.lock().len()
    }

    /// Blocks until an HTTP request has been submitted and returns it.
    pub fn recv(&self) -> IoResult<Request> {
        match self.messages.pop() {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(rq),
            None => Err(IoError::other("thread unblocked")),
        }
    }

    /// Same as `recv()` but doesn't block longer than timeout
    pub fn recv_timeout(&self, timeout: Duration) -> IoResult<Option<Request>> {
        match self.messages.pop_timeout(timeout) {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(Some(rq)),
            None => Ok(None),
        }
    }

    /// Same as `recv()` but doesn't block.
    pub fn try_recv(&self) -> IoResult<Option<Request>> {
        match self.messages.try_pop() {
            Some(Message::Error(err)) => Err(err),
            Some(Message::NewRequest(rq)) => Ok(Some(rq)),
            None => Ok(None),
        }
    }

    /// Unblock thread stuck in recv() or incoming_requests().
    /// If there are several such threads, only one is unblocked.
    /// This method allows graceful shutdown of server.
    pub fn unblock(&self) {
        self.messages.unblock();
    }
}

impl Iterator for IncomingRequests<'_> {
    type Item = Request;
    fn next(&mut self) -> Option<Request> {
        self.server.recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.close.store(true, Relaxed);
        // Connect briefly to ourselves to unblock the accept thread
        let maybe_stream = match &self.listening_addr {
            ListenAddr::IP(addr) => TcpStream::connect(addr).map(Connection::from),
            #[cfg(unix)]
            ListenAddr::Unix(addr) => {
                // TODO: use connect_addr when its stabilized.
                let path = addr.as_pathname().unwrap();
                std::os::unix::net::UnixStream::connect(path).map(Connection::from)
            }
        };
        if let Ok(stream) = maybe_stream {
            let _ = stream.shutdown(Shutdown::Both);
        }

        #[cfg(unix)]
        if let ListenAddr::Unix(addr) = &self.listening_addr
            && let Some(path) = addr.as_pathname()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}
