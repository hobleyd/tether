//! Servers that announce themselves on the local network, as iOS finds them.
//! Apps may not send multicast themselves without Apple's leave, so this asks
//! the system's Bonjour service, through the C API in dns_sd.h. The names it
//! finds need nothing special to connect to: iOS looks them up like any other.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tether_core::client::Changed;
pub use tether_core::nearby::*;

type Ref = *mut c_void;
type BrowseReply =
    extern "C" fn(Ref, u32, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type ResolveReply =
    extern "C" fn(Ref, u32, u32, i32, *const c_char, *const c_char, u16, u16, *const u8, *mut c_void);

const FLAG_ADD: u32 = 2;

unsafe extern "C" {
    fn DNSServiceBrowse(
        out: *mut Ref,
        flags: u32,
        interface: u32,
        kind: *const c_char,
        domain: *const c_char,
        reply: BrowseReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceResolve(
        out: *mut Ref,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        reply: ResolveReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(r: Ref) -> c_int;
    fn DNSServiceProcessResult(r: Ref) -> i32;
    fn DNSServiceRefDeallocate(r: Ref);
}

/// What the callbacks below were told. They run inside `Query::process`.
enum Event {
    Added { name: CString, kind: CString, domain: CString, interface: u32 },
    Removed { name: CString, interface: u32 },
    Resolved(Option<Nearby>),
    Failed,
}

/// Where a query's callback leaves its events.
type Events = Mutex<Vec<Event>>;

extern "C" fn browsed(
    _: Ref,
    flags: u32,
    interface: u32,
    error: i32,
    name: *const c_char,
    kind: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: the context is the query's `events`, which outlives it, and on
    // success the strings are valid for this call.
    let (events, text) = unsafe { (&*(context as *const Events), |p| CStr::from_ptr(p).to_owned()) };
    let event = if error != 0 {
        Event::Failed
    } else if flags & FLAG_ADD != 0 {
        Event::Added { name: text(name), kind: text(kind), domain: text(domain), interface }
    } else {
        Event::Removed { name: text(name), interface }
    };
    events.lock().unwrap().push(event);
}

extern "C" fn resolved(
    _: Ref,
    _: u32,
    _: u32,
    error: i32,
    _: *const c_char,
    host: *const c_char,
    port: u16,
    text_len: u16,
    text: *const u8,
    context: *mut c_void,
) {
    // SAFETY: as above; the text record has the given length.
    let events = unsafe { &*(context as *const Events) };
    let event = if error != 0 {
        Event::Failed
    } else {
        let (host, record) = unsafe {
            let record: &[u8] =
                if text.is_null() { &[] } else { std::slice::from_raw_parts(text, text_len as usize) };
            (CStr::from_ptr(host).to_string_lossy(), record)
        };
        let get = |k| value(record, k).unwrap_or_default();
        // The port is in network order.
        Event::Resolved(Nearby::new(&host, u16::from_be(port), &get(NAME), &get(USER)))
    };
    events.lock().unwrap().push(event);
}

struct Query {
    query: Ref,
    /// Boxed, as the callback has its address.
    events: Box<Events>,
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: made by a successful call and freed only here, before `events`.
        unsafe { DNSServiceRefDeallocate(self.query) }
    }
}

impl Query {
    fn new(start: impl FnOnce(*mut Ref, *mut c_void) -> i32) -> Option<Query> {
        let events: Box<Events> = Box::default();
        let mut query = std::ptr::null_mut();
        let error = start(&mut query, &raw const *events as *mut c_void);
        (error == 0 && !query.is_null()).then_some(Query { query, events })
    }

    fn browse() -> Option<Query> {
        let kind = CString::new(SERVICE).ok()?;
        // SAFETY: valid strings and pointers; a null domain means the default.
        Query::new(|out, context| unsafe {
            DNSServiceBrowse(out, 0, 0, kind.as_ptr(), std::ptr::null(), browsed, context)
        })
    }

    fn resolve(name: &CStr, kind: &CStr, domain: &CStr, interface: u32) -> Option<Query> {
        // SAFETY: valid strings and pointers.
        Query::new(|out, context| unsafe {
            let (n, k, d) = (name.as_ptr(), kind.as_ptr(), domain.as_ptr());
            DNSServiceResolve(out, 0, interface, n, k, d, resolved, context)
        })
    }

    fn poll_fd(&self) -> libc::pollfd {
        // SAFETY: a live query.
        libc::pollfd { fd: unsafe { DNSServiceRefSockFD(self.query) }, events: libc::POLLIN, revents: 0 }
    }

    /// Take what has arrived. Blocks unless there is something.
    fn process(&self) -> Vec<Event> {
        // SAFETY: a live query, used by this thread only.
        let error = unsafe { DNSServiceProcessResult(self.query) };
        let mut events = std::mem::take(&mut *self.events.lock().unwrap());
        if error != 0 {
            events.push(Event::Failed);
        }
        events
    }
}

type Found = Arc<Mutex<BTreeMap<CString, Nearby>>>;

/// Keeps a list of the servers on the local network until dropped.
pub struct Browser {
    stop: Arc<AtomicBool>,
    found: Found,
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Browser {
    /// `changed` is called when there is one more or less.
    pub fn start(changed: Changed) -> Browser {
        let (stop, found) = (Arc::new(AtomicBool::new(false)), Found::default());
        let (stop2, found2) = (stop.clone(), found.clone());
        std::thread::spawn(move || {
            let stopped = || stop2.load(Ordering::Relaxed);
            while !stopped() {
                watch(&stopped, &found2, &changed);
                // The service failed, or the user has not allowed it (yet).
                found2.lock().unwrap().clear();
                if !stopped() {
                    changed();
                }
                let again = Instant::now() + Duration::from_secs(5);
                while !stopped() && Instant::now() < again {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
        Browser { stop, found }
    }

    pub fn all(&self) -> Vec<Nearby> {
        let mut all: Vec<_> = self.found.lock().unwrap().values().cloned().collect();
        all.sort();
        all.dedup();
        all
    }
}

/// Follow what comes and goes, until stopped or something fails.
fn watch(stopped: &dyn Fn() -> bool, found: &Found, changed: &Changed) {
    let Some(browse) = Query::browse() else { return };
    // The networks each one is on.
    let mut on: HashMap<CString, HashSet<u32>> = HashMap::new();
    let mut resolving: Vec<(CString, Query)> = vec![];
    while !stopped() {
        let mut fds: Vec<_> =
            std::iter::once(&browse).chain(resolving.iter().map(|r| &r.1)).map(Query::poll_fd).collect();
        // SAFETY: a valid array of the given length.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 500) } <= 0 {
            continue;
        }
        // From the end, as finished ones are removed.
        for i in (0..resolving.len()).rev().filter(|i| fds[i + 1].revents != 0) {
            let events = resolving[i].1.process();
            // Being woken does not mean that the answer is there yet.
            if events.is_empty() {
                continue;
            }
            for e in events {
                if let Event::Resolved(Some(n)) = e {
                    found.lock().unwrap().insert(resolving[i].0.clone(), n);
                    changed();
                }
            }
            resolving.swap_remove(i);
        }
        if fds[0].revents == 0 {
            continue;
        }
        for e in browse.process() {
            match e {
                Event::Added { name, kind, domain, interface } => {
                    if !on.contains_key(&name) && on.len() >= MOST {
                        continue;
                    }
                    let networks = on.entry(name.clone()).or_default();
                    networks.insert(interface);
                    // One network is enough to learn the name.
                    if networks.len() == 1
                        && let Some(q) = Query::resolve(&name, &kind, &domain, interface)
                    {
                        resolving.push((name, q));
                    }
                }
                Event::Removed { name, interface } => {
                    let Some(networks) = on.get_mut(&name) else { continue };
                    networks.remove(&interface);
                    if networks.is_empty() {
                        on.remove(&name);
                        resolving.retain(|r| r.0 != name);
                        found.lock().unwrap().remove(&name);
                        changed();
                    }
                }
                Event::Resolved(_) => {}
                Event::Failed => return,
            }
        }
    }
}
