# 14/11/2026
Finally had the time to pick up this project again (my uni is stealing my soul), I also worked a little bit on this project the other day but I forgot to add it to the devlog. 

The other day I worked on the sequence.rs file, most of the time was spent trying to understand what the wrapping_sub function does. Also learned that variables that start with '_' supress unused variable compiler warning

Today I'm working on ring_buffer.rs, this struct is supposed to be a fixed size circular buffer that does not use heap memory. **Why avoid heap memory?** When allocating heap memory the kernel needs to look for free memory blocks and manage internal fragmentation, this introduces unpredicatble latency also known as **jitter**. 

Challenge of the day: understanding *MaybeUninit* and *unsafe* keyword

# 22/11/2026

Slow and steady wins the race. Only worked on the state rewind logic today, understanding **rewind_and_query** function declaration was harder than the logic. 

Learned about **traits** and **generic parameter bounds**.

# 29/11/2026
Not much time today, worked on math.rs. Understanding the math of the circle intersection was the hard path.

# 21/12/2026
Uni projects done, finally can work on this again.

Finished *protocol.rs* today. Most of it was small, just calling functions I made earlier.

Still need to think about: the shooter's own entity is in the snapshot, so the ray can hit the shooter at t = 0, and the ray length coming from the ticker needs to be the actual max range instead of a unit vector.

# 22/12/2026
Worked on `game-server/src/ticker.rs` today, the big one. Implemented the `ClientEntry` helpers, the 128 Hz loop with `tokio::time::interval`, `handle_datagram`, and all five steps of `tick_once`.

`run` was simple enough once I understood `interval.tick().await`. I set `MissedTickBehavior::Skip` so a slow tick doesn't cause a burst of catch-up ticks. In `handle_datagram` most of the work is defensive: deserialize with bincode, drop malformed packets, ignore NaN/inf, register unknown clients lazily, and check the sequence with `is_sequence_newer` before updating movement and fire intent. Learned that movement should be stored on the client entry and simulated at fixed `dt` instead of moving once per packet, otherwise speed depends on the client's packet rate.

`tick_once` was the tricky part: drain UDP, physics, hit registration, snapshot, broadcast. I had to use the **two-phase borrow pattern** for hit registration — collect fire events into a `Vec`, run rewind queries, then apply damage in a separate loop. Also had to sort entities by id before storing the snapshot because `find_entity` does a binary search, and HashMap order is random. Each client gets the snapshot with its own `last_processed_seq` so reconciliation works for multiple clients.

Challenge of the day: fighting the borrow checker in `tick_once` and understanding why we can't mutate health while iterating over clients and reading the ring buffer at the same time.

Still need to think about: snapshot is recorded after hit registration, so on loopback the shot timestamp might be newer than the newest snapshot and rewind returns `None` (shots miss). Also the arena size and spawn position need to match the client later.