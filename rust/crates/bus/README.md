# bus

A fixed-capacity message queue and frozen subscription sets, generic over your message type.
There is no I/O, async runtime or locking.

- `Queue<M>` reserves its memory when built. Messages come out in the order they went in, so
  what a handler appends is delivered after everything already waiting (breadth-first).
- The capacity is the number of messages **one turn** may append: taking one out frees no room,
  and `clear` starts the next turn. A full queue returns `QueueFull`; it never drops an older
  message. Abandon the turn when that happens.
- `SubscriptionsBuilder<TAGS>` collects who receives each message tag at start-up, and `freeze`
  turns it into read-only `Subscriptions<TAGS>`. A `Subscriber` is a place from 0 to 63, and
  every message is delivered in ascending place, whatever the order of registration.

The loop that calls your handlers is yours: the bus holds no callbacks.

```rust
use bus::{Queue, Subscriber, Subscriptions, SubscriptionsBuilder};

#[derive(Clone, Copy)]
enum Message {
    Request,
    Reply,
}

const TAGS: usize = 2;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let first = Subscriber::new(0).ok_or("no such place")?;
    let second = Subscriber::new(1).ok_or("no such place")?;

    let mut builder = SubscriptionsBuilder::<TAGS>::new();
    builder.subscribe(Message::Request as usize, second)?;
    builder.subscribe(Message::Request as usize, first)?;
    builder.subscribe(Message::Reply as usize, first)?;
    let subscriptions: Subscriptions<TAGS> = builder.freeze();

    let mut queue = Queue::new(16)?;
    queue.push(Message::Request)?;
    let mut delivered = Vec::new();
    while let Some((index, message)) = queue.pop() {
        for subscriber in subscriptions.subscribers(message as usize)? {
            delivered.push((index, subscriber.place()));
            if matches!(message, Message::Request) {
                queue.push(Message::Reply)?;
            }
        }
    }
    queue.clear();

    // Both receive the request before either reply is delivered.
    assert_eq!(delivered, [(0, 0), (0, 1), (1, 0), (2, 0)]);
    Ok(())
}
```
