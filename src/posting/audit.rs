use super::event::from_history;
use super::{Event, Index};
use crate::Sequence;
use crate::primary::Primary;
use std::cmp::Ordering;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Difference {
    Missing(Event),
    Extra(Event),
    WrongAction { expected: Event, actual: Event },
}

#[derive(Clone, Debug)]
pub struct Audit {
    pub through: Sequence,
    pub expected: usize,
    pub actual: usize,
    pub difference_count: usize,
    pub examples: Vec<Difference>,
}

impl Audit {
    pub fn consistent(&self) -> bool {
        self.difference_count == 0
    }

    fn difference(&mut self, sample_budget: usize, example: impl FnOnce() -> Difference) {
        self.difference_count += 1;
        if self.examples.len() < sample_budget {
            self.examples.push(example());
        }
    }
}

pub fn audit(primary: &Primary, index: &Index, through: Sequence, sample_budget: usize) -> Audit {
    let expected = from_history(primary, through);
    let mut report = Audit {
        through,
        expected: expected.len(),
        actual: 0,
        difference_count: 0,
        examples: Vec::new(),
    };
    let mut left = expected.iter().peekable();
    let mut right = index.window(0, through).peekable();
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(expected), Some(actual)) => expected.coordinate().cmp(&actual.coordinate()),
        };
        match order {
            Ordering::Less => {
                let event = left.next().expect("left event");
                report.difference(sample_budget, || Difference::Missing(event.clone()));
            }
            Ordering::Greater => {
                let event = right.next().expect("right event");
                report.actual += 1;
                report.difference(sample_budget, || Difference::Extra(event.clone()));
            }
            Ordering::Equal => {
                let expected = left.next().expect("left event");
                let actual = right.next().expect("right event");
                report.actual += 1;
                if expected.action != actual.action {
                    report.difference(sample_budget, || Difference::WrongAction {
                        expected: expected.clone(),
                        actual: actual.clone(),
                    });
                }
            }
        }
    }
    report
}
