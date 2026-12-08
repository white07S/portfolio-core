use std::rc::Rc;

use bus::{
    InvalidCapacity, Queue, QueueFull, Subscriber, SubscriberSet, Subscriptions, SubscriptionsBuilder,
    UnknownTag,
};

#[expect(clippy::unwrap_used, reason = "a test helper with places below the limit")]
fn at(place: u8) -> Subscriber {
    Subscriber::new(place).unwrap()
}

fn places(set: SubscriberSet) -> Vec<u8> {
    set.into_iter().map(Subscriber::place).collect()
}

#[test]
fn delivery_is_breadth_first_with_one_total_order() {
    let mut builder = SubscriptionsBuilder::<3>::new();
    for (tag, place) in [(0, 1), (0, 0), (1, 1), (2, 0)] {
        builder.subscribe(tag, at(place)).unwrap();
    }
    let subscriptions = builder.freeze();
    let mut queue = Queue::new(8).unwrap();
    queue.push(0_usize).unwrap();

    let mut delivered = Vec::new();
    while let Some((index, tag)) = queue.pop() {
        for subscriber in subscriptions.subscribers(tag).unwrap() {
            delivered.push((index, tag, subscriber.place()));
            // The first message's handlers answer with tags 1 and 2; tag 1's answers with 2.
            match (tag, subscriber.place()) {
                (0, 0) => queue.push(1).unwrap(),
                (0, 1) => queue.push(2).unwrap(),
                (1, _) => queue.push(2).unwrap(),
                _ => {}
            }
        }
    }

    assert_eq!(delivered, [(0, 0, 0), (0, 0, 1), (1, 1, 1), (2, 2, 0), (3, 2, 0)]);
}

#[test]
fn a_full_queue_refuses_and_keeps_what_is_waiting() {
    let mut queue = Queue::new(2).unwrap();
    queue.push('a').unwrap();
    queue.push('b').unwrap();
    assert_eq!(queue.push('c'), Err(QueueFull { capacity: 2 }));
    assert_eq!(queue.pop(), Some((0, 'a')));
    assert_eq!(queue.pop(), Some((1, 'b')));
    assert_eq!(queue.pop(), None);
}

#[test]
fn only_clearing_frees_room() {
    let mut queue = Queue::new(1).unwrap();
    queue.push(1).unwrap();
    assert_eq!(queue.pop(), Some((0, 1)));
    assert_eq!(queue.push(2), Err(QueueFull { capacity: 1 }));
    queue.clear();
    queue.push(3).unwrap();
    assert_eq!(queue.pop(), Some((0, 3)));
    queue.clear();
    queue.push(4).unwrap();
    queue.clear();
    assert_eq!(queue.pop(), None);
}

#[test]
fn clearing_drops_the_waiting_messages() {
    let message = Rc::new(());
    let mut queue = Queue::new(3).unwrap();
    for _ in 0..3 {
        queue.push(Rc::clone(&message)).unwrap();
    }
    drop(queue.pop());
    queue.clear();
    assert_eq!(Rc::strong_count(&message), 1);
}

#[test]
fn zero_sized_messages_are_bounded_too() {
    let mut queue = Queue::new(1).unwrap();
    queue.push(()).unwrap();
    assert_eq!(queue.push(()), Err(QueueFull { capacity: 1 }));
}

#[test]
fn unusable_capacities_are_refused() {
    assert_eq!(Queue::<u64>::new(0).unwrap_err(), InvalidCapacity::Zero);
    assert_eq!(
        Queue::<u64>::new(usize::MAX).unwrap_err(),
        InvalidCapacity::TooLarge { capacity: usize::MAX }
    );
}

#[test]
fn subscriber_places_and_message_tags_are_bounded() {
    assert!(Subscriber::new(Subscriber::LIMIT).is_none());
    let mut builder = SubscriptionsBuilder::<2>::new();
    for place in [63, 0, 63] {
        builder.subscribe(0, at(place)).unwrap();
    }
    assert_eq!(builder.subscribe(2, at(0)), Err(UnknownTag { tag: 2 }));
    let subscriptions = builder.freeze();
    assert_eq!(places(subscriptions.subscribers(0).unwrap()), [0, 63]);
    assert_eq!(places(subscriptions.subscribers(1).unwrap()), [0_u8; 0]);
    assert_eq!(subscriptions.subscribers(2), Err(UnknownTag { tag: 2 }));
}

#[test]
fn sizes_are_pinned() {
    assert_eq!(size_of::<Subscriber>(), 1);
    assert_eq!(size_of::<SubscriberSet>(), 8);
    assert_eq!(size_of::<Subscriptions<16>>(), 128);
}
