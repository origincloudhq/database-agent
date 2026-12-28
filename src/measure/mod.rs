//! What the agent measures for the customer's metrics, and the counting of one
//! run. An engine's counters fall without anything having ended: they start
//! again after a crash, and a dropped database takes its share of a sum with
//! it. So the agent does its own counting: a run begins with the agent, with
//! every counter at 0, and adds what each source grew by.

mod node;
mod sampler;

pub use sampler::Sampler;

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// The largest value the service takes: 2^53 − 1.
const MAX_VALUE: u64 = (1 << 53) - 1;

/// What was counted since the run began, by the contract's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Counter {
    Transactions,
    NewConnections,
    FailedLogins,
    ReadBytes,
    WriteBytes,
    CpuMilliseconds,
    DiskReadBytes,
    DiskWriteBytes,
}

impl Counter {
    /// Comes from the engine: left out while it does not run.
    fn is_the_engines(self) -> bool {
        matches!(
            self,
            Self::Transactions
                | Self::NewConnections
                | Self::FailedLogins
                | Self::ReadBytes
                | Self::WriteBytes
        )
    }
}

/// What is the case now, by the contract's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    StorageUsedBytes,
    OpenConnections,
}

/// The `measurements` of a report. A value that is missing is not known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Measurements {
    /// Names the count the counters belong to.
    pub run: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub counters: BTreeMap<Counter, u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub levels: BTreeMap<Level, u64>,
}

impl Measurements {
    pub fn is_empty(&self) -> bool {
        self.counters.is_empty() && self.levels.is_empty()
    }

    fn set_counter(&mut self, counter: Counter, value: u64) {
        if value <= MAX_VALUE {
            self.counters.insert(counter, value);
        }
    }

    fn set_level(&mut self, level: Level, value: u64) {
        if value <= MAX_VALUE {
            self.levels.insert(level, value);
        }
    }

    /// Without what comes from the engine, for a report of one that does not run.
    pub fn leave_out_the_engines(&mut self) {
        self.counters.retain(|c, _| !c.is_the_engines());
        self.levels.remove(&Level::OpenConnections);
    }
}

/// One value of the smallest thing the engine or the system counts for, such as
/// one database's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub counter: Counter,
    pub source: String,
    pub value: u64,
    /// Changes when the source says it was reset: it then counts from 0, also
    /// when its value is higher than before.
    pub epoch: String,
}

/// What one read of the engine gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineReading {
    pub samples: Vec<Sample>,
    /// `None` when the customer's connections cannot be told from the agent's.
    pub open_connections: Option<u64>,
}

#[derive(Default)]
struct Mark {
    value: u64,
    epoch: String,
}

/// Sources that are read together, such as the rows of one statement.
#[derive(Default)]
struct Group {
    /// The first read of a group is where its sources count from. A source
    /// that appears later is new and counts from 0.
    marks: Option<HashMap<(Counter, String), Mark>>,
}

impl Group {
    /// Adds to `totals` what each source grew by since the last read.
    fn add(&mut self, samples: Vec<Sample>, totals: &mut BTreeMap<Counter, u64>) {
        let first = self.marks.is_none();
        let mut before = self.marks.take().unwrap_or_default();
        let mut marks = HashMap::new();
        for sample in samples {
            let key = (sample.counter, sample.source);
            let mut mark = Mark {
                value: sample.value,
                epoch: sample.epoch,
            };
            let grew = match before.remove(&key) {
                None if first => 0,
                None => mark.value,
                // The node's CPU time cannot begin again within a run: a
                // slightly lower value is the kernel's accounting, and adding
                // the whole of it would be far more than was done.
                Some(last) if key.0 == Counter::CpuMilliseconds && mark.value < last.value => {
                    mark.value = last.value;
                    0
                }
                Some(last) if mark.epoch != last.epoch || mark.value < last.value => mark.value,
                Some(last) => mark.value - last.value,
            };
            let total = totals.entry(key.0).or_default();
            *total = total.saturating_add(grew);
            marks.insert(key, mark);
        }
        self.marks = Some(marks);
    }
}

/// The counting of one run of the agent.
pub struct Run {
    id: String,
    totals: BTreeMap<Counter, u64>,
    engine: Group,
    cpu: Group,
    disk: Group,
}

impl Run {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            id: random_uuid()?,
            totals: BTreeMap::new(),
            engine: Group::default(),
            cpu: Group::default(),
            disk: Group::default(),
        })
    }

    fn measurements(&self) -> Measurements {
        Measurements {
            run: self.id.clone(),
            ..Measurements::default()
        }
    }

    /// The totals of the counters `samples` holds.
    fn count(
        group: &mut Group,
        totals: &mut BTreeMap<Counter, u64>,
        samples: Vec<Sample>,
        into: &mut Measurements,
    ) {
        let counters: Vec<Counter> = samples.iter().map(|s| s.counter).collect();
        group.add(samples, totals);
        for counter in counters {
            into.set_counter(counter, totals[&counter]);
        }
    }
}

/// A version 4 UUID, derived from nothing.
fn random_uuid() -> std::io::Result<String> {
    let mut b = [0u8; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(source: &str, value: u64, epoch: &str) -> Sample {
        Sample {
            counter: Counter::Transactions,
            source: source.into(),
            value,
            epoch: epoch.into(),
        }
    }

    #[test]
    fn a_run_adds_what_each_source_grew_by() {
        let mut group = Group::default();
        let mut totals = BTreeMap::new();
        let mut read = |samples: Vec<Sample>| {
            group.add(samples, &mut totals);
            totals.get(&Counter::Transactions).copied().unwrap_or(0)
        };
        // The first read is where the sources count from.
        assert_eq!(read(vec![sample("a", 100, ""), sample("b", 50, "")]), 0);
        assert_eq!(read(vec![sample("a", 110, ""), sample("b", 50, "")]), 10);
        // A dropped database keeps what it added; a new one counts from 0.
        assert_eq!(read(vec![sample("a", 111, ""), sample("c", 7, "")]), 18);
        // Lower than before: it began again.
        assert_eq!(read(vec![sample("a", 3, ""), sample("c", 7, "")]), 21);
        // Reset, although the value is higher.
        assert_eq!(read(vec![sample("a", 9, "later"), sample("c", 7, "")]), 30);
        assert_eq!(read(vec![sample("a", 9, "later"), sample("c", 7, "")]), 30);
    }

    #[test]
    fn cpu_time_that_steps_back_adds_nothing() {
        let mut group = Group::default();
        let mut totals = BTreeMap::new();
        for value in [1000, 1500, 1490, 1500, 1600] {
            let samples = vec![Sample {
                counter: Counter::CpuMilliseconds,
                ..sample("cpu", value, "")
            }];
            group.add(samples, &mut totals);
        }
        assert_eq!(totals[&Counter::CpuMilliseconds], 600);
    }

    #[test]
    fn a_report_holds_the_contracts_names() {
        let mut m = Run::new().unwrap().measurements();
        m.run = "r".into();
        for c in [
            Counter::Transactions,
            Counter::NewConnections,
            Counter::FailedLogins,
            Counter::ReadBytes,
            Counter::WriteBytes,
            Counter::CpuMilliseconds,
            Counter::DiskReadBytes,
            Counter::DiskWriteBytes,
        ] {
            m.set_counter(c, 1);
        }
        m.set_level(Level::StorageUsedBytes, 2);
        m.set_level(Level::OpenConnections, MAX_VALUE + 1);
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"run":"r","counters":{"transactions":1,"new_connections":1,"failed_logins":1,"read_bytes":1,"write_bytes":1,"cpu_milliseconds":1,"disk_read_bytes":1,"disk_write_bytes":1},"levels":{"storage_used_bytes":2}}"#
        );
        m.set_level(Level::OpenConnections, 3);
        m.leave_out_the_engines();
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"run":"r","counters":{"cpu_milliseconds":1,"disk_read_bytes":1,"disk_write_bytes":1},"levels":{"storage_used_bytes":2}}"#
        );
    }

    #[test]
    fn a_run_is_a_random_uuid() {
        let a = random_uuid().unwrap();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert_ne!(a, random_uuid().unwrap());
    }
}
