//! Fan-out of events to the connected panels (SSE). Remembers the last value of each event to replay it to a new
//! client, and counts clients: measurers only work while somebody is watching.
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch};

#[derive(Clone)]
pub struct Event {
    pub name: &'static str,
    pub data: Arc<str>,
}

pub struct Hub {
    tx: broadcast::Sender<Event>,
    last: Mutex<Vec<(&'static str, Arc<str>)>>,
    clients: watch::Sender<usize>,
}

impl Hub {
    pub fn new() -> Arc<Hub> {
        Arc::new(Hub { tx: broadcast::channel(64).0, last: Mutex::new(vec![]), clients: watch::channel(0).0 })
    }

    /// Send without remembering (values that are re-sent soon anyway, like the fast ones).
    pub fn send(&self, name: &'static str, data: String) {
        let _ = self.tx.send(Event { name, data: data.into() });
    }

    /// Remember and send, unless equal to the last value.
    pub fn set(&self, name: &'static str, data: String) {
        let mut l = self.last.lock().unwrap();
        if let Some(x) = l.iter_mut().find(|x| x.0 == name) {
            if &*x.1 == data.as_str() {
                return;
            }
            x.1 = data.into();
            let _ = self.tx.send(Event { name, data: x.1.clone() });
        } else {
            let d: Arc<str> = data.into();
            l.push((name, d.clone()));
            let _ = self.tx.send(Event { name, data: d });
        }
    }

    /// Forget a value (clients get `null`).
    pub fn clear(&self, name: &'static str) {
        let mut l = self.last.lock().unwrap();
        let n = l.len();
        l.retain(|x| x.0 != name);
        if l.len() != n {
            let _ = self.tx.send(Event { name, data: "null".into() });
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<str>> {
        self.last.lock().unwrap().iter().find(|x| x.0 == name).map(|x| x.1.clone())
    }

    pub fn snapshot(&self) -> Vec<Event> {
        self.last.lock().unwrap().iter().map(|x| Event { name: x.0, data: x.1.clone() }).collect()
    }

    pub fn subscribe(self: &Arc<Self>) -> (Vec<Event>, broadcast::Receiver<Event>, Guard) {
        let rx = self.tx.subscribe();
        self.clients.send_modify(|n| *n += 1);
        (self.snapshot(), rx, Guard(self.clone()))
    }

    pub fn clients(&self) -> watch::Receiver<usize> {
        self.clients.subscribe()
    }

    pub fn count(&self) -> usize {
        *self.clients.borrow()
    }
}

/// Counts as one connected client while alive.
pub struct Guard(Arc<Hub>);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.clients.send_modify(|n| *n = n.saturating_sub(1));
    }
}

pub async fn wait_for_clients(rx: &mut watch::Receiver<usize>) {
    let _ = rx.wait_for(|n| *n > 0).await;
}
