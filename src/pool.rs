use crate::errors::{KodeBridgeError, Result};
#[cfg(windows)]
use crate::transport::WindowsServerVerification;
use crate::transport::{Endpoint, IpcStream};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, trace, warn};

/// Configuration for connection pool
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PoolConfig {
    /// Maximum number of connections in the pool
    pub max_size: usize,
    /// Minimum number of idle connections to maintain
    pub min_idle: usize,
    /// Maximum time a connection can be idle before being closed (in milliseconds)
    pub max_idle_time_ms: u64,
    /// Maximum time to wait for a connection from the pool (in milliseconds)
    pub connection_timeout_ms: u64,
    /// Time to wait between connection attempts (in milliseconds)
    pub retry_delay_ms: u64,
    /// Maximum number of retry attempts
    pub max_retries: usize,
    /// Concurrent request limit
    pub max_concurrent_requests: usize,
    /// Rate limiting: max requests per second
    pub max_requests_per_second: Option<f64>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_size: 64,                 // 增加到2的幂次，更好的内存对齐
            min_idle: 8,                  // 减少最小空闲连接
            max_idle_time_ms: 120_000,    // 2分钟 - 进一步减少空闲时间
            connection_timeout_ms: 3_000, // 减少连接超时到3秒
            retry_delay_ms: 10,           // 减少重试延迟到10ms
            max_retries: 2,               // 减少重试次数到2次
            max_concurrent_requests: 32,
            max_requests_per_second: None,
        }
    }
}

impl PoolConfig {
    /// Get max idle time as Duration
    pub const fn max_idle_time(&self) -> Duration {
        Duration::from_millis(self.max_idle_time_ms)
    }

    /// Get connection timeout as Duration
    pub const fn connection_timeout(&self) -> Duration {
        Duration::from_millis(self.connection_timeout_ms)
    }

    /// Get retry delay as Duration
    pub const fn retry_delay(&self) -> Duration {
        Duration::from_millis(self.retry_delay_ms)
    }
}

/// A pooled connection wrapper.
pub struct PooledConnection {
    inner: Option<IpcStream>,
    permit: Option<OwnedSemaphorePermit>,
    created_at: Instant,
    last_used: Instant,
    reusable: bool,
    pool: Arc<ConnectionPoolInner>,
}

impl PooledConnection {
    fn new(stream: IpcStream, permit: OwnedSemaphorePermit, pool: Arc<ConnectionPoolInner>) -> Self {
        let now = Instant::now();
        Self {
            inner: Some(stream),
            permit: Some(permit),
            created_at: now,
            last_used: now,
            reusable: true,
            pool,
        }
    }

    /// Borrow the stream, disabling reuse until [`Self::mark_reusable`] is called.
    pub fn stream(&mut self) -> Option<&mut IpcStream> {
        self.last_used = Instant::now();
        self.reusable = false;
        self.inner.as_mut()
    }

    /// Allow reuse after the response has been fully consumed.
    pub const fn mark_reusable(&mut self) {
        self.reusable = true;
    }

    /// Take ownership of the underlying stream
    pub fn into_stream(mut self) -> Option<IpcStream> {
        self.reusable = false;
        if let Some(permit) = self.permit.take() {
            self.pool
                .active_connections
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            drop(permit);
        }
        self.inner.take()
    }

    /// Mark the connection as broken so it is not returned to the pool.
    pub const fn invalidate(&mut self) {
        self.reusable = false;
    }

    /// Check if connection is still valid
    pub fn is_valid(&self) -> bool {
        self.inner.is_some() && self.last_used.elapsed() < self.pool.config.max_idle_time()
    }

    /// Get connection age
    pub fn age(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// Get idle time
    pub fn idle_time(&self) -> Duration {
        self.last_used.elapsed()
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if let Some(stream) = self.inner.take() {
            if let Some(permit) = self.permit.take() {
                self.pool.return_connection(stream, permit, self.reusable);
            }
        }
    }
}

struct IdleConnection {
    stream: IpcStream,
    last_used: Instant,
    permit: OwnedSemaphorePermit,
}

/// Internal pool state with PUT request optimization
struct ConnectionPoolInner {
    endpoint: Endpoint,
    config: PoolConfig,
    connections: Mutex<VecDeque<IdleConnection>>,
    semaphore: Arc<Semaphore>,
    idle_available: Notify,
    /// Number of checked-out connections currently in use.
    active_connections: std::sync::atomic::AtomicUsize,
    #[cfg(windows)]
    windows_server_verification: WindowsServerVerification,
}

impl ConnectionPoolInner {
    fn new(endpoint: Endpoint, config: PoolConfig) -> Self {
        Self {
            endpoint,
            semaphore: Arc::new(Semaphore::new(config.max_size)),
            idle_available: Notify::new(),
            connections: Mutex::new(VecDeque::new()),
            active_connections: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(windows)]
            windows_server_verification: WindowsServerVerification::default(),
            config,
        }
    }

    #[cfg(windows)]
    fn new_with_windows_server_verification(
        endpoint: Endpoint,
        config: PoolConfig,
        verification: WindowsServerVerification,
    ) -> Self {
        let mut inner = Self::new(endpoint, config);
        inner.windows_server_verification = verification;
        inner
    }

    async fn connect(&self) -> std::io::Result<IpcStream> {
        #[cfg(windows)]
        {
            IpcStream::connect_with_windows_server_verification(&self.endpoint, self.windows_server_verification).await
        }
        #[cfg(not(windows))]
        {
            IpcStream::connect(&self.endpoint).await
        }
    }

    /// Get a fresh connection for PUT requests, bypassing normal pool
    async fn get_fresh_connection(&self) -> Result<IpcStream> {
        let mut last_error = None;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            match self.connect().await {
                Ok(stream) => {
                    debug!("Created fresh connection for PUT request");
                    return Ok(stream);
                }
                Err(e) => {
                    warn!("Fresh connection attempt {} failed: {}", attempt + 1, e);
                    last_error = Some(e);
                }
            }
        }

        Err(KodeBridgeError::connection(format!(
            "Failed to create fresh connection: {}",
            last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Unknown error".to_string())
        )))
    }

    /// 预热新连接池，为PUT请求做准备
    async fn preheat_fresh_connections(&self, count: usize) {
        let mut successful = 0;
        for _ in 0..count {
            let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_owned() else {
                break;
            };

            match self.connect().await {
                Ok(stream) => {
                    self.connections.lock().push_back(IdleConnection {
                        stream,
                        last_used: Instant::now(),
                        permit,
                    });
                    self.idle_available.notify_one();
                    successful += 1;
                }
                Err(_) => {
                    drop(permit);
                    break;
                }
            }
        }
        if successful > 0 {
            debug!("Preheated {} fresh connections", successful);
        }
    }

    async fn create_connection(&self) -> Result<IpcStream> {
        let mut last_error = None;
        let mut delay = self.config.retry_delay();
        let max_delay = Duration::from_millis(200); // 限制最大延迟为200ms

        for attempt in 0..self.config.max_retries {
            if attempt > 0 {
                // 优化的指数退避，避免过长的延迟
                tokio::time::sleep(delay).await;
                delay = std::cmp::min(delay * 2, max_delay);
            }

            match self.connect().await {
                Ok(stream) => {
                    debug!("Created new connection on attempt {}", attempt + 1);
                    return Ok(stream);
                }
                Err(e) => {
                    warn!("Connection attempt {} failed: {}", attempt + 1, e);
                    last_error = Some(e);
                }
            }
        }

        Err(KodeBridgeError::connection(format!(
            "Failed to get fresh connection and no pooled connections available: {}",
            last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Unknown error".to_string())
        )))
    }

    fn get_pooled_connection(&self) -> Option<(IpcStream, OwnedSemaphorePermit)> {
        let mut connections = self.connections.lock();

        let now = Instant::now();
        while let Some(idle) = connections.front() {
            if now.duration_since(idle.last_used) > self.config.max_idle_time() {
                connections.pop_front();
            } else {
                break;
            }
        }

        connections.pop_front().map(|idle| {
            trace!("Reusing pooled connection, {} remaining", connections.len());
            (idle.stream, idle.permit)
        })
    }

    async fn take_idle_or_reserve(&self) -> Result<(Option<IpcStream>, OwnedSemaphorePermit)> {
        let acquire = Arc::clone(&self.semaphore).acquire_owned();
        tokio::pin!(acquire);
        let permit = loop {
            let returned = self.idle_available.notified();
            tokio::pin!(returned);
            // Register before inspecting the queue so concurrent returns cannot be missed.
            returned.as_mut().enable();
            if let Some((stream, permit)) = self.get_pooled_connection() {
                return Ok((Some(stream), permit));
            }
            tokio::select! {
                permit = &mut acquire => break permit.map_err(|_| KodeBridgeError::custom("Semaphore closed"))?,
                () = returned => {
                    // Claim a returned stream before registering another notification.
                    if let Some((stream, permit)) = self.get_pooled_connection() {
                        return Ok((Some(stream), permit));
                    }
                }
            }
        };

        // A reusable stream may have arrived as the semaphore granted capacity.
        Ok(self
            .get_pooled_connection()
            .map_or((None, permit), |(stream, idle_permit)| (Some(stream), idle_permit)))
    }

    fn return_connection(&self, stream: IpcStream, permit: OwnedSemaphorePermit, reusable: bool) {
        self.active_connections
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);

        if !reusable {
            trace!("Dropping broken pooled connection");
            return;
        }

        let (kept, pool_size) = {
            let mut connections = self.connections.lock();

            if connections.len() < self.config.max_size {
                connections.push_back(IdleConnection {
                    stream,
                    last_used: Instant::now(),
                    permit,
                });
                (true, connections.len())
            } else {
                (false, connections.len())
            }
        };

        if kept {
            self.idle_available.notify_one();
            trace!("Returned connection to pool, {} total", pool_size);
        } else {
            trace!("Pool full, dropping connection");
        }
    }
}

/// High-performance connection pool for IPC connections
#[derive(Clone)]
pub struct ConnectionPool {
    inner: Arc<ConnectionPoolInner>,
}

impl ConnectionPool {
    /// Create a new connection pool
    pub fn new(endpoint: Endpoint, config: PoolConfig) -> Self {
        Self {
            inner: Arc::new(ConnectionPoolInner::new(endpoint, config)),
        }
    }

    #[cfg(windows)]
    pub(crate) fn new_with_windows_server_verification(
        endpoint: Endpoint,
        config: PoolConfig,
        verification: WindowsServerVerification,
    ) -> Self {
        Self {
            inner: Arc::new(ConnectionPoolInner::new_with_windows_server_verification(
                endpoint,
                config,
                verification,
            )),
        }
    }

    /// Create a connection pool with default configuration
    pub fn with_default_config(endpoint: Endpoint) -> Self {
        Self::new(endpoint, PoolConfig::default())
    }

    /// Get a connection from the pool
    pub async fn get_connection(&self) -> Result<PooledConnection> {
        let (stream, permit) = if let Some(connection) = self.inner.get_pooled_connection() {
            connection
        } else {
            let timeout = self.inner.config.connection_timeout();
            let (idle, permit) = tokio::time::timeout(timeout, self.inner.take_idle_or_reserve())
                .await
                .map_err(|_| KodeBridgeError::timeout(timeout.as_millis() as u64))??;
            let stream = match idle {
                Some(stream) => stream,
                None => self.inner.create_connection().await?,
            };
            (stream, permit)
        };
        self.inner
            .active_connections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(PooledConnection::new(stream, permit, Arc::clone(&self.inner)))
    }

    /// Get a fresh connection optimized for PUT requests
    pub async fn get_fresh_connection(&self) -> Result<PooledConnection> {
        let permit = tokio::time::timeout(
            Duration::from_millis(100),
            Arc::clone(&self.inner.semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| KodeBridgeError::timeout(100))?
        .map_err(|_| KodeBridgeError::custom("Semaphore closed"))?;

        match self.inner.get_fresh_connection().await {
            Ok(stream) => {
                self.inner
                    .active_connections
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(PooledConnection::new(stream, permit, Arc::clone(&self.inner)))
            }
            Err(e) => Err(e),
        }
    }

    /// Preheat fresh connections for better PUT performance
    pub async fn preheat_for_puts(&self, count: usize) {
        self.inner.preheat_fresh_connections(count).await;
    }

    /// Get multiple connections for concurrent operations
    pub async fn get_connections(&self, count: usize) -> Result<Vec<PooledConnection>> {
        let mut connections = Vec::with_capacity(count);

        // Use semaphore to control concurrent acquisition
        let mut tasks = Vec::new();
        for _ in 0..count {
            let pool = self.clone();
            tasks.push(tokio::spawn(async move { pool.get_connection().await }));
        }

        // Wait for all connection acquisitions to complete
        for task in tasks {
            match task.await {
                Ok(Ok(conn)) => connections.push(conn),
                Ok(Err(e)) => return Err(e),
                Err(e) => return Err(KodeBridgeError::custom(format!("Task failed: {}", e))),
            }
        }

        Ok(connections)
    }

    /// Get pool statistics
    pub fn stats(&self) -> PoolStats {
        let connections = self.inner.connections.lock();
        let active_count = self
            .inner
            .active_connections
            .load(std::sync::atomic::Ordering::Relaxed);
        PoolStats {
            total_connections: connections.len() + active_count,
            available_permits: self.inner.semaphore.available_permits(),
            max_size: self.inner.config.max_size,
            active_connections: active_count,
        }
    }

    /// Close all pooled connections
    pub fn close(&self) {
        self.inner.connections.lock().clear();
        debug!("Closed all pooled connections");
    }
}

/// Pool statistics
#[derive(Debug, Clone)]
pub struct PoolStats {
    pub total_connections: usize,
    pub available_permits: usize,
    pub max_size: usize,
    pub active_connections: usize,
}

impl std::fmt::Display for PoolStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Pool(connections: {}, active: {}, permits: {}, max: {})",
            self.total_connections, self.active_connections, self.available_permits, self.max_size
        )
    }
}
