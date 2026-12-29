//! Async single-flight: concurrent requests for one key share one
//! computation, which runs as a task of its own.
//!
//! For a cache filled by async work on the request runtime (3D Tiles
//! content, vector tiles). A waiter awaits a channel and parks no thread, so
//! it is safe on a request worker, where `ds_cache`'s guard wait is not (root
//! CLAUDE.md Critical Rule 7, #1200). Disconnecting a waiter cancels its wait
//! only; the computation runs on and fills the cache, so it must bound itself
//! with admission and a deadline. Results are not kept after the flight: the
//! caller's cache does that.
use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::watch;

type Results<K, V> = HashMap<K, watch::Receiver<Option<V>>>;

/// The computations in flight, by key. Clones share them.
pub struct Flights<K, V>(Arc<Mutex<Results<K, V>>>);

impl<K, V> Clone for Flights<K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K, V> Default for Flights<K, V> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

/// How [`Flights::join`] answers one key.
pub enum Joined<V> {
    /// The value was resident once the map was locked: a computation ended
    /// between the caller's own lookup and this one.
    Resident(V),
    /// Another request is computing it.
    Shared(Flight<V>),
    /// This request started computing it.
    Started(Flight<V>),
}

/// A computation in flight.
pub struct Flight<V>(watch::Receiver<Option<V>>);

impl<V: Clone> Flight<V> {
    /// The computation's result, or `None` when it panicked or its runtime
    /// shut down.
    pub async fn wait(mut self) -> Option<V> {
        let result = self.0.wait_for(Option::is_some).await.ok()?;
        result.clone()
    }
}

/// Removes the flight however its task ends. Dropping the task's sender
/// also wakes the waiters.
struct Landing<K: Eq + Hash, V> {
    key: K,
    flights: Flights<K, V>,
}

impl<K: Eq + Hash, V> Drop for Landing<K, V> {
    fn drop(&mut self) {
        self.flights.lock().remove(&self.key);
    }
}

impl<K, V> Flights<K, V> {
    fn lock(&self) -> MutexGuard<'_, Results<K, V>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many computations are in flight.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<K, V> Flights<K, V>
where
    K: Clone + Eq + Hash + Send + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// The computation of `key`: `resident`'s value if it is there by now,
    /// the one in flight, or a new task running `start`'s future. `resident`
    /// and `start` are called under the map's lock and must not block. Call
    /// on a Tokio runtime.
    pub fn join<F>(
        &self,
        key: K,
        resident: impl FnOnce() -> Option<V>,
        start: impl FnOnce() -> F,
    ) -> Joined<V>
    where
        F: Future<Output = V> + Send + 'static,
    {
        let mut flights = self.lock();
        if let Some(value) = resident() {
            return Joined::Resident(value);
        }
        if let Some(receiver) = flights.get(&key) {
            return Joined::Shared(Flight(receiver.clone()));
        }
        let work = start();
        let (sender, receiver) = watch::channel(None);
        flights.insert(key.clone(), receiver.clone());
        let landing = Landing {
            key,
            flights: self.clone(),
        };
        // No await between registering and spawning: a cancelled request
        // cannot leave a flight without an owner.
        tokio::spawn(async move {
            let _landing = landing;
            let value = work.await;
            sender.send_replace(Some(value));
        });
        Joined::Started(Flight(receiver))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

    fn wait<V>(joined: Joined<V>) -> Flight<V> {
        match joined {
            Joined::Shared(flight) | Joined::Started(flight) => flight,
            Joined::Resident(_) => panic!("nothing is resident"),
        }
    }

    /// Everyone in flight gets the one result, a dropped waiter leaves the
    /// computation running, and the flight is gone once it lands.
    #[tokio::test]
    async fn requests_share_one_computation_that_outlives_its_waiters() {
        let flights = Flights::<u8, u32>::default();
        let release = Arc::new(Notify::new());
        let gate = release.clone();
        let started = flights.join(
            1,
            || None,
            || async move {
                gate.notified().await;
                7
            },
        );
        assert!(matches!(started, Joined::Started(_)));
        drop(started);
        let shared = flights.join(1, || None, || async { unreachable!("one computation") });
        assert!(matches!(shared, Joined::Shared(_)));
        assert_eq!(flights.len(), 1);
        release.notify_one();
        assert_eq!(wait(shared).wait().await, Some(7));
        while !flights.is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            flights.join(1, || Some(7), || async { unreachable!("resident") }),
            Joined::Resident(7)
        ));
    }

    #[tokio::test]
    async fn a_panic_wakes_the_waiters_and_ends_the_flight() {
        let flights = Flights::<u8, u32>::default();
        let flight = flights.join(1, || None, || async { panic!("injected") });
        assert_eq!(wait(flight).wait().await, None);
        while !flights.is_empty() {
            tokio::task::yield_now().await;
        }
    }
}
