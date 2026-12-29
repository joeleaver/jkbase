# A health check for disks

Status: approved, built in the [steps below](#7-tests-and-order-of-work): first the agent's answer, then the server's question (`jkbase-server/src/disk_health/`), which logs, counts and writes reports. Then what the moves for [disk copies](disk-backups-design.md) make of it (`mover.rs`, `moved.rs`): it decides which copies begin and which count. Then the first two [steps](#2-getting-out) for a guest that hangs (`steps.rs`, `hands.rs`, `ledger.rs`): a pause and resume, and the end of a copy that is on. Then the [mail keeper's part](#4-mail-vms) (`left.rs`, `mail_vm/keeper.rs`): it restarts a mail VM that still hangs. **No other VM is restarted for its disk yet**; that comes in the later steps. It adds a question about the data disk to the health checks there are, and says what may follow from the answer.
It covers every VM with a data disk: an app's, a dedicated database's, a mail server's. **[FC]** marks what was read in Firecracker 1.15.1's source or documents.

## In short

- **The host asks, the agent writes.** A question carries a number; the agent writes it to the data disk, syncs, and says so. An idle guest is thereby given something to do.
- **The answer decides about that VM alone**, and about whether its own [disk copy](disk-backups-design.md) counts. What the host sees by itself decides whether anything may be done at all.
- **Slow is what still moves.** A VM whose device completes requests, or that may be short of CPU, isn't taken for hung, however long it takes.
- **If the host's own disk hangs, no VM is touched.** A new VM would hang on the same disk.
- **Each step is milder than the next, and taken once:** pause and resume, end the copy and move back, restart. An app and a mail VM may be restarted, a database VM is only reported at first.

## What it builds on

| What | Gives | Where |
|---|---|---|
| The agent's health answer | An answer from memory, for the host alone | `jkbase-agent/src/http.rs` |
| Agent watchdog | The rounds, the backoff (10 min to 1 h) and the limit of 4 restarts a round | `agent_watchdog/` |
| Mail keeper | The same for mail VMs, at its own pace. It stays the only one that restarts them | `mail_vm/watch.rs`, `pace.rs` |
| Moves of a running VM's drive, with a hard budget for the pause | Pause and resume; the way back from a copy's device | `disk_moves.rs`, `disk_sweep.rs` |
| Does Firecracker answer; does a thread of it wait for a disk | Two of the host's own signals | `jkbase-orch/src/pause.rs`, `disk_sweep.rs` |

## 1. The question

`GET /_jkbase/health?disk=<number>`. A thread in the agent overwrites one 4 KiB block of its own file beside `volumes/` on the data disk and calls `fsync`.
**The answer comes at once, from memory:** the last number done and how long it took or why it failed, and how long the open one has waited. The host asks again until its number is done.

```json
"disk": {
  "last": { "number": 41, "took_ms": 3, "error": "write: No space left on device (os error 28)" },
  "open": { "number": 42, "waited_ms": 1200 }
}
```

`last` and `open` are `null` if there is none, `error` is left out if the block was written (`jkbase_common::disk_check`).
An error that came before anything was asked of the disk has `"untried": true` beside it.

- So a hung disk never hangs the answer, "the disk hangs" and "the agent is silent" are told apart, and no threads pile up: while a write is open no other begins, whatever is asked.
- **An error is an answer.** Disk full or read-only is at most 200 bytes in its own words, never taken for a hang. The host logs it, escaped; the owner is told it later (section 6).
- **An error without a write is none** (`untried`): the check's file name is taken by something else, or the agent has no thread or file handle left. It says neither "well" nor "hung", so it is "can't tell".
- **The answer waits for nothing.** It comes from memory, and whatever else the agent does on the disk, such as starting a server that ended, happens on threads of its own, without a lock that the answer needs.
- **Any number but the last one done is a new question,** a lower one too. The last one done is answered from memory and not written again. What isn't one whole number of 64 bits gets a 400 and starts nothing.
- **The host picks its numbers at random** and has one question open per VM. Nobody can then have an answer ready before the question, and a number from before a restart of the server never passes for a new one.
- **An old agent ignores the query** and answers without `disk`: "can't tell", never "hung". So does a VM without a data disk. The protocol number stays, as a higher one would recycle every VM at adoption. Turned down: a path of its own. A field that is left out already says that the question isn't known.
- **Nothing is made or started before the first question.**
- Turned down: `/_jkbase/sync`. With nothing to write it asks nothing of the disk.

**Who may ask.** The host alone: `/_jkbase/health` is refused by the proxy, and by the agent for whatever comes over loopback, from the VM's own addresses or with the proxy's headers. A tenant with full rights in its VM is a match for anything inside it, the agent too; that is why the answer decides about that VM alone.

**The file** is `.jkbase-disk-check` in the disk's root, which a tenant with full rights in its VM can reach. The agent holds the root open since it mounted it and looks up that one name in it, without opening it: only a plain file with one link, at most 4 KiB long, is then opened, and only one that begins with the agent's own words, or is empty or all zeros, as a first write that was cut short leaves it, is written.
Anything else (a link, a hard link, a directory, a FIFO, a device, somebody's file) is an error and stays as it is. It is looked at anew for each question.
The file is one block that is overwritten in place, so the disk's size on the host doesn't grow with the questions. It goes into the disk's copies like everything else, and is known as the agent's after a restore. Nothing reads the root's list: the copy check lists it only to see that it can, databases, mail and apps have their own directories.

**What it proves:** a request went to Firecracker, on to its device, and the completion came back. It says nothing about the host's own disk, which may show a hang later than the guest does. That is why the host looks for itself.

### What the host sees without the guest

| Signal | Says | Doesn't say |
|---|---|---|
| `cachestat` on the new device (`page_cache.rs`), empty by rule before the move | Unwritten pages after it: the guest's writes arrive there, as only Firecracker writes to it | That the guest heard of it |
| `stat` and `inflight` of the loop or dm device; whether dm is suspended | Requests open, and whether any completes | Anything about an idle guest. Writes show late, at writeback |
| Firecracker answers `GET /`; its threads' states | Its main thread, which does the I/O, isn't stuck in the host | Whether the guest is well |
| The CPU time the VM had, and the time it waited for a CPU (cgroup: `cpu.stat`, and `some` in `cpu.pressure`) | Whether it may be too short of CPU to get to its own write | What it works at |
| **The host's own disk:** a small synced write in the data directory, once a round and only if some VM is in doubt | Whether storage answers at all | |

`cachestat` needs the device opened, which can hold up a loop's release: only the mover, who has it open, may ask, and for it the writes that the new device was given count as well as those that wait for it. The five-minute check does without. It looks at the host's signals only once a question is open for 2 s, and every 5 s from then on.
It reads everything that may wait for a disk on threads of its own, one of each kind per VM at most, and waits for none without a limit.

Neither side is enough: the host can't see a completion that never reached the guest, and the guest may lie. **The agent's answer decides "well", the host's signals decide between "slow", "host" and "guest".**
Turned down: host signals alone (idle looks like hung); the answer alone (slow looks like hung).
Turned down as a base: Firecracker's metrics. They must be set before boot **[FC]**, so running VMs have none, and the file is written by a process that may be the attacker's. Their queue counters are worth having in reports later.

### The verdict

A pure function over the samples, like `decide.rs`, one for all roles:

| Verdict | When | Then |
|---|---|---|
| Well | The number is done, or the disk came back with an error, which is logged and counted apart | – |
| Slow | Not done, but between two looks the device completed more requests than the check's own write costs (8 at most), or the VM wanted over half a CPU: what it used and what it waited for, together | Wait; say so once after 10 min |
| Host | Firecracker doesn't answer or waits for a disk, or its device has open requests and completes none, or the host's own write hangs | **No VM is touched.** One alert for the host |
| Guest | Not done for 30 s, and in looks that span at least 20 s: nothing open on the host, Firecracker answers, the device completes nothing, CPU to spare | [Steps](#2-getting-out) |
| Silent | No answer from the agent at all | The watchdog's rules for a silent agent, plus the look at the host |
| Can't tell | Old agent, no data disk, an error without a write (`untried`), nonsense, signals that are missing, don't fit or span too little, VM being started, stopped, slept, moved, deployed or upgraded | Nothing |

- **30 s:** single commits stalled for up to 14 s in the copy tests on a slow disk, for 9 s without a copy. Doubt always goes to the milder verdict.
- **What the CPU is looked at for.** With nothing open and nothing completed for 30 s the disk isn't slow. But the write may not have reached it: the guest's kernel needs a little CPU to send it, and a guest at full load, or one that the host lets wait, may not get to it. That the agent and Firecracker answer speaks against it, but proves it only for their own threads.
- **Used and waited for count together,** so the limit means the same on an idle and on an overloaded host: a guest that spins wants a whole CPU, however little it gets. A cgroup's own limit (a mail VM has one CPU) needs no signal of its own: whoever is held back by it has used all of it.
- **Half of one CPU, however many the VM has** (an app's has 4, a database's and a mail server's 1). A single thread of the guest's kernel can keep the file system's journal waiting, and uses one CPU at most. One pause between two looks above the limit is enough for "slow".
- **Not less:** work in the guest says nothing about its disk. An idle VM with a frozen disk used 1.5 to 2.4% of a CPU on a host at load 25; a limit of 1% took that for work. An app that serves from memory below the limit doesn't hide a hang; one above it does, until it does less.
- A guest that spins is "slow" by this table if its write isn't done, and stays so. If its disk is well it is "well": the guest's kernel gives the agent its turn. "Silent" is told by the agent alone, spinning or not.
- **Late writes.** The guest syncs its own write at once, so its kernel's write-back delays don't matter. The host's do: what the guest wrote before may reach the device up to half a minute later, and makes one check "slow". The next one, 30 s later, sees none of it.
- **20 s of looks, not two of any distance.** The kernel counts the wait for a CPU up to 2 s late, and on an overloaded host a look can take 5 s or come to nothing. Between two looks 5 s apart a VM that gets no CPU at all could then seem to have it to spare; over 20 s at least 13 of them show. A check's looks begin after 2 to 4 s and span about 25 s when it is 30 s old. If some were late it goes on for up to 60 s, and then can't tell. The strict rule for databases wants the same span, and counts from the end of the check before. "Slow" and "host" need no span, as doubt goes to them. Nor does "silent" as a report. What follows from it needs the span and CPU to spare first, as a VM that waits for a CPU is silent too: so do [the moves](#when-it-is-asked).
- Without `cpu.pressure` (a kernel without pressure counts) the signals are incomplete: "can't tell".
- Turned down: the use alone (a guest that spins on an overloaded host looks idle); the average over all looks (a burst would hide less, but the doubt would go to "guest"); no CPU signal at all.
- Every answer is used only if the VM's incarnation is the same before and after, as in `mail_vm/watch.rs`. Nor is it used if somebody is seen at work on the VM: whoever has its lock may pause it, so the check starts over. The look at a mail VM's fence every 30 s takes that lock too, but only to keep others off. The guest runs on, so it doesn't count. If its fence can't be proven the VM is cut off until a later look at the fence, 30 s at least. The check looks for that each time it takes the host's signals, about every 5 s, and then starts over: a guest that was cut off isn't silent.

### When it is asked

1. **Before each move there: the baseline.** It takes the place of the sync before a copy, with the same 3 s; an agent that can't tell is asked for the sync as before, and a sleep keeps its own. It is asked without the VM's lock, and counts only if the same VM still runs once the lock is taken. A mail VM is asked until a hang is told from a slow disk, as it is copied then too.
2. **After each move, both ways,** at once and then each second, without holding the VM's lock. The way back has no baseline and waits for no answer: what was known before the move there holds for it. After it the guest is looked at for 10 minutes at most.
3. **Every 5 minutes** per running VM with a data disk, spread out; not if its device completed writes since, but at least hourly. The first round comes 1 to 6 minutes after the VM's or the server's start. After any verdict but "well" and "can't tell" it is asked again 30 s later. It is a loop of its own beside the watchdog, with its own connections, so that nothing about a disk can add to or delay the watchdog's and the keeper's probes. Turned down: with every probe (a synced write each 30 s per VM); after every wake.

One asks a VM at a time: the five-minute check leaves out one that a move or a step is asking. While steps are taken no move of that VM begins, and a look after a move waits for them. **If the five-minute check finds while that look goes on that the VM hangs, it is as if the look had found it:** the VM is marked and counted by the brake, and after the move there the copy is void, also if a step healed it meanwhile and the guest then says it is well. That holds for the look after the way back too. "Silent" is a hang here only with CPU to spare, as for the look itself.

**A question is no activity.** It goes to the VM's address, never through the proxy, whose requests count as use. It is asked only of a VM that runs, wakes none, and puts off no sleep. The check's own write is among those its device completed, and is to be left out when asking whether the guest wrote.
**Its CPU time counts as the project's,** like that of the watchdog's questions. Its traffic doesn't: [the bill](#6-what-is-seen).

| Baseline | After the move there | The copy | The VM |
|---|---|---|---|
| Well | Well | Counts | – |
| Well | An error, or no word of the disk any more | Void: the new device may be the cause. The next try begins with what it says then | – |
| Well | Slow | Waits for "well" until the reading ends, and at least 40 s from the move; else void | – |
| Well | Guest, silent | **Void** | After "guest" the steps; a silent one is the watchdog's |
| Well | Host | Void | Left alone, moved back when that works |
| Slow | not moved | Later, as any move a slow disk refuses | – |
| Hung before | – | An app's: none, the watchdog has it. **A mail VM's: made all the same**, as the copy design says: it may be the last there is | Its move isn't blamed |
| An error | The same, or well | Counts: a full disk is copied like any other | – |
| Can't tell: an old agent, `untried`, nonsense | The same, or an answer about the disk | Counts, as before there was a question. **Silent or hung after the move: void** | – |
| Can't be asked: cut off from the network | – | Counts, as before | – |
| Host | not moved | Later | – |

- By its construction a frozen view is exact whatever the guest does later. **It is still void:** a copy counts only if its guest was well after it. Turned down: keeping it on that argument.
- **"Silent" counts as a hang here only if the VM had CPU to spare,** in looks that span 20 s, as for "guest". Else it is taken like "slow": before a move there is none, a mail VM's neither, and after it the copy is void unless the guest is well in time. But no move is blamed: a few VMs that wait for a CPU on a busy host would else put the brake on.
- **The 20 s fit into the 40 s.** Such looks add up to "guest" or "silent" 31 to 38 s after the move, also if each takes the 5 s it may. If one more is late, or the device still completes earlier writes, it isn't told in time: the copy is void, the VM comes back, and is looked at there for up to 10 minutes.
- **The way back** happens in any case. A copy that was read and exact before it stays good; a hang after it is the VM's trouble, not the copy's.
- **After a hang following a move the VM isn't moved again until it boots anew,** nor by a server that was restarted: a mark in `/run`, by Firecracker's process, says so. Its disk is copied when it sleeps. A mark that can't be read counts as one.
- **It waits until the look after the move there is decided,** however the copy went and however fast the disk was read: its pause and the drive's new path can heal a hang, and then nobody would hear of it. "Well" ends the wait at once, and so does a VM that is gone. A hang is told after about 35 s. The way back begins once the reading ends, and then no later than 40 s after the move. Meanwhile all is as during the reading: the VM can sleep, boot and be deleted, and a server that stops moves it back without waiting. If the snapshot runs full by then, only its view ends; what was read was found exact before. A look that is cut short undecided is logged with the VM's name, and its copy is void.
- **No look after a move takes a step.** The five-minute check does, once it has its own "guest". The way back asks nobody: whatever a look finds, or if there was none, a moved VM comes back.
- **A brake for all:** hangs after moves at 2 tenants in 24 hours alert the operator; at 3 tenants and a fifth of the tenants moved in that time, running VMs aren't moved until the operator removes the file `disk-copy-moves-held` in the data directory. It outlives a restart of the server; the count doesn't. Sleeping disks go on. It counts tenants, not persons: one with many VMs counts once, and nobody's many moves hide the rest. A hang of a VM that a server before this one moved marks it but isn't counted, as nobody knows whether it was well before. One that woke on the copy's device counts from its way back.
- **A VM that is marked, or held by the brake, is no failed copy.** Its disk is looked at again every 15 minutes, and copied once the VM sleeps, boots anew or the file is gone.

## 2. Getting out

Only from the verdict "guest" of the five-minute check. The VM's lock is tried for and never queued for.
**Right before each step** the question is asked once more and must still be open after 2 s, the host's own write must answer again, and from the looks that led to the verdict up to now what "guest" asks for must still hold: nothing moved, nothing open or waiting on the host, and CPU to spare. A VM that may be short of CPU gets no step. Then, with the lock held, it must be the same VM still, running and in nobody's hands. If anything doesn't fit nothing is done, and the next check comes 30 s later.
**30 s after each step** the VM is checked anew. Only another "guest" leads to the next one.

| Step | What it can heal | Costs the customer |
|---|---|---|
| 0. Report: samples, thread states, console tail (`disk_health/report.rs`). **Without one there is no step** | Nothing; a step may take the evidence away | – |
| 1. Pause and resume, with the hard budget of a move | A lost notice to the device: a resume kicks every queue **[FC]**. Not a stuck host | Milliseconds, half a second at most by our budget |
| 2. If on a copy's device: end the copy, move to loop B | Whatever is wrong with the dm device; it also tells the guest of a changed drive **[FC]** | A pause; that night's copy |
| 3. Sync, 10 s at most, stop, boot from cold | All but the host's disk and damage on the disk itself | Seconds to a minute away, open connections, memory, and writes never synced. **Synced ones stay:** the host's kernel has them, whoever kills Firecracker |

- Which step healed it is logged, stands at the end of the report and is counted in the daily line.
- **Step 1 is a move's pause with no move in it,** by the same code, and only if Firecracker answers fast enough for it to fit. **Step 2 is the sweep's way back,** after the copy was made void and its copier lost its say. If the first try fails, the sweeper goes on with it.
- **No step 2 for a VM that hung before its move,** as a mail VM's disk is copied then on purpose: that copy may be the last there is. It goes on, and the way back after the reading takes the disk off the device anyway.
- **No VM stays paused.** A thread of its own resumes it when the budget is up, whatever the work does. The pause is on a thread that owns the lock, so nobody who gives up waiting can cut it short. A planned stop of the server waits for it and lets no other begin. A VM that doesn't say it runs is asked again, and killed if it can't be resumed, as after any move. After a crash the next server looks at each VM that a step was noted for, and resumes it before adoption.
- **Step 3 restarts the one VM**, not the project: stop it as a failed sleep does, then wake it. A healthy database VM beside an app isn't touched. Turned down: the deploy path.
- **A VM in doubt is never snapshotted**, or the hang would sleep and wake with it. One that falls idle is stopped: that is step 3 at a moment when nobody is there.
- **Loops:** the watchdog's `Tracker` counts disk hangs and silences together (10 min, doubled to 1 h, 4 a round). After 3 restarts in a day for a disk hang the VM is only reported until it was well for a day. Steps 1 and 2 at most once per hang, 3 times a day, so 6 pauses. A VM that sleeps and wakes still hung has another Firecracker, and may get them again within those three. They are noted before the pause in a file in `/run` by the VM's name: it outlives restarts of the server and of the VM. If it can't be read or written there is no step. If the pause then doesn't come about, they are used up all the same, and a warning says why: given back, they could be tried without end. For a mail VM, no step because of any of these limits means [a restart](#4-mail-vms). A hang is over once the disk answers.
- If the kill can't be proven, slot and disk stay taken.

**Never by itself:** a restart while the host's disk hangs; a restart for "slow" or "can't tell"; putting back an older copy; deleting, checking or repairing a disk; mounting it; calling a copy good; two VMs on one disk; a second restart inside the backoff.

## 3. Managed databases

**A database beside its app** (the default) is in the app's VM, so the app's rules hold, with one more: **the restart for a disk hang waits as long as a database VM's would.**
**A dedicated database VM** is asked like any other VM.

Three things are asked apart, and only the first two can ever lead to a restart: does the agent answer, does the disk answer, does the engine answer (its port, and its status through the agent).

| It is | Looks like | Then |
|---|---|---|
| Recovering, compacting, in a big query | Engine late or not listening; agent and disk answer; CPU or device moves | Nothing, however long. After 10 min a line for the owner |
| On a busy host disk | Disk late, requests complete | Nothing |
| On a hung host disk | "Host" | The host's alert |
| Engine stuck, all else well | Agent and disk answer, the engine doesn't, nothing moves | Report. **Never restarted by us:** it can't be told from a long wait inside the engine. The owner can |
| Hung | **All of these, at every look for 10 minutes:** the disk's number not done or the agent silent, no more requests completed, counted from the end of the check before, than the check's own write costs (8 at most), under a tenth of a CPU used and under half of one wanted, Firecracker answers, the host's own disk answers, and step 1 didn't help | Report, or step 3 |

A recovery, compaction or query can't pass the last row: each uses the CPU or the disk, and none keeps a 4 KiB write waiting for 10 minutes with nothing going on. An idle database passes the disk question.
**Why a tenth here:** this row also takes a silent agent, where no answer shows that the guest gets its turn, and leads to more than the others. So the engine must do next to nothing. Not less than that, or an idle VM wouldn't pass, and a count of nothing would look like a month without a false one.

What a restart risks: confirmed transactions no more than any kill does; writes in flight end unanswered, and clients can't tell whether they took; connections break; the engine replays its log, longer the more there is.
**A restart in the middle of a recovery begins it anew**, so a wrong one can loop: hence 10 minutes, and one restart per 24 h for a database.

**Report only at first,** and count what the last row *would* have done. Step 3 is switched on once that count had no false one for a month. Turned down: the app's two minutes; asking the engine for a write of our own (it is the tenant's data, and a full or busy engine would fail it).

## 4. Mail VMs

The keeper stays the only one that restarts them. `watch::look` has one more answer, `DiskHangs`, by the verdict "guest" above. After step 1, and step 2 if a copy is on, it leads to `Revive`, with the pace there is.
Whatever leads there, **not while the host's disk hangs.**

- **The keeper asks no disk question of its own.** The five-minute check notes in memory (`left.rs`) which VMs hang though no step is left for them, with what it saw. The next verdict about the VM, whatever it is, takes that away or says it anew, about every minute while the hang lasts. Turned down: a second question by the keeper, and counting steps there too. An agent that doesn't answer the keeper is silent, as before.
- **No step is left** if this hang had its steps, **and also if it can't get any:** the VM had its three for the day, or what was done before can't be read or noted. The steps are there to spare the VM a restart. Without them it would hang until somebody comes, and a restart costs a reconnect, within the keeper's pace. If a step only doesn't fit now (the VM is busy, Firecracker too slow for the pause) it is tried again at the next check, and there is no restart.
- **Not without the hang's report,** as with the steps.
- **One last look right before the restart,** the same as before a step: the switch is looked for afresh, the question must be open for 2 s, the host's own write must answer, and nothing may have moved since the looks that led to the verdict. Then, with the VM's lock held, it must be the same VM, running, in nobody's hands, its mailboxes on and its network up. The lock is kept until the VM is down. If anything doesn't fit nothing is done until the next "guest".
- **Not while a copy of its disk is at work.** Step 2 ends one, but not that of a VM that hung before its move, nor if there is no step 2 left. It goes on, its way back takes the disk off the device, and the next "guest" leads on. What a copy only left behind holds up nothing: the boot sees to it.
- **The pace.** A restart for the disk counts as a death: the first start comes at once, the next after 30 s, doubled up to an hour. The answers of a VM that hangs on its disk don't make up for earlier trouble.

| It is | Why it isn't taken for a hang |
|---|---|
| In the hold after a restore | The row is `starting`, and the keeper looks only at `on`. The driver has its own three hours and tries. No copy, so no move. A disk hang then is reported, and ends as a failed try |
| Upgrading | The same by its state; the upgrade has its own deadlines and its way back. A restart in between could start the wrong version on the disk |
| Asleep, falling asleep, waking | Not `Running`: `Rests`. Nobody wakes it to ask. One that begins to fall asleep during the last look has its lock |
| Cut off by its fence | `Rests` |
| Off or revoked | No VM |
| Indexing, or in a large export or delivery | Something moves: slow |
| Its mail server stuck, agent and disk well | The probe letters shut the gate after an hour. Not a reason to restart here |

A restart costs clients a reconnect, and mail on its way waits at the edge. Turned down: the watchdog for mail VMs too (two that restart one VM).

## 5. A hostile guest

| It tries to | What stops it |
|---|---|
| Say "well" while it hangs | Only itself is hurt. If no write ever arrived at the new device after a move, its copy is void whatever it says |
| Say "hung", or nothing, to void copies | Its own only; the usual growing pauses between tries; then no moves until it boots anew. The operator has an error line, and its copies show as late |
| Hold up the copies of others by its answers | Before a move 3 s are waited for it, up to 3 s more for the sync of an agent that can't tell, and up to 90 s for a mail VM that hangs. After the move, once the reading ends, no later than 40 s after the move, and the snapshot stays that long. Only its own copy waits, but there is one at a time, so those behind it wait too |
| Answer late on purpose, spin, or keep something moving | "Slow" for ever: it is left alone |
| Take the CPU from others, so that they look hung | They wait for it, which counts as wanting it: "slow" |
| Be restarted without end | The `Tracker`, the daily limits, 4 a round; for a mail VM the keeper's pace, as if it had died. Each costs what the owner's own restart costs |
| Stop everybody's copies | The brake counts tenants, and only for running VMs. The operator is alerted at the second, and sleeping disks go on |
| Hang on purpose (a frozen file system) to be paused, or to have the host work | A hang takes 30 s to be told and gets one pause, and one way back if its own copy is on. 3 hangs a day. The pause is its own, half a second at most by our budget, and holds up nobody else's VM. Its copy is void. It isn't moved again until it boots anew if it was found to hang while a look after a move went on, also if a step healed it then, or if it still hangs after the way back |
| Fake a hung host, so that nobody is restarted | "Host" for one VM holds up only that VM. For all it takes the host's own write, which no guest answers for |
| Make the host work or wait | One question open per VM, 2 s and 64 KiB an answer, no lock held. Its write is one block every 5 minutes |
| Have the agent write or open something of its choice | [The file](#1-the-question): one name, looked at before it is opened |
| Have its own traffic for free | Only the question's connection comes off its bill, 8 KiB each way at most |
| Fill logs or disks | One line per change of verdict, 6 an hour per VM, then a count. 10 reports a project, the guest's words at most 64 KiB, escaped and never parsed |

## 6. What is seen

- **Operator:** an error line per hang of a guest's disk with VM, role, verdict, whether and which way it was moved, whether steps follow and why not; a line for each step and for which one healed it; the report file, with the steps and a mail VM's restart at its end; an error line for each such restart, with why no step was left and where the report is; one alert for the host rather than one per VM; the brake; the count of restarts that would have been. For mail also in `GET /admin/mail/planes`.
- **Owner:** in the app's own log, in fixed words: "the VM's disk stopped answering; it was restarted", with the time. For a database "doesn't answer, not restarted; `jkbase restart` does", and that this also restarts the app. For a copy two new reasons, "the app didn't answer after its disk was moved" and "the disk took too long to answer" (`DiskAttempt`). Never a device, path or other VM.
- **The words.** "Guest" is an error: "the VM's disk doesn't answer". "Silent" is a warning: "the VM's agent doesn't answer", which says nothing about the disk, as a guest that keeps all its CPUs busy is silent too; its report says so as well. The end of either, and of any other line, is "the VM is well again".
- **The host's alerts.** If its own write hangs: "the host's disk doesn't answer", and a line when it does again. If that is well but the host holds up VMs' disks (verdict "host"): one error with their number, once an hour while it lasts, and at once when it begins again or the number grows, 6 of those an hour. A number at least twice the highest said in that hour is said whatever that limit, so guests that look held up on and off can't hide that the host holds up many more. One line says when there are none any more. Each such VM has a line of its own at info.
- **The bill.** The check's own traffic isn't billed. After each question the kernel's counts of its connection give the bytes both ways, headers, set-up and repeats included, and the next metering tick takes them off that VM's TAP bytes, each way, never below zero. What a tick in the middle of a question billed too early comes off the next one. It is an estimate, seldom more than crossed the TAP for that connection, and at most 8 KiB a question each way; an honest one costs about 2.7 KB both ways: it is two requests. Still billed, up to about 200 bytes a question: ARP, a second frame at the connection's end, and SYNs that nothing answers. A question whose tick finds a TAP made anew, or a server that just started, isn't made up for.
  - **Measured on 2026-12-29** in one real VM with a data disk and a bun app, 30 minutes without a visitor, the bill's ticks set against the TAP's counters and a capture. Five questions, 1.74 KB from the VM and 0.96 KB to it each. All of the first and 0.83 KB of the second came off the bill, so 132 bytes a question stayed on it.
  - **What an idle VM is still billed is nearly all ours too:** 863 KB in those 30 minutes, about 1.2 GB in a month awake, from the log shipper, which then asked every 2 s, and the watchdog (every 30 s). Neither takes its traffic off the bill as the check does. Since then the log shipper's question waits up to 30 s for a line, so a quiet app is asked twice a minute instead of thirty times. By calculation, not measured: about 200 MB a month in all, half of it for the logs and half for the watchdog. A VM keeps the agent it was started with, and one from before that is asked every 2 s until its next cold start.
- **Limits:** a line per change of verdict, 6 an hour for each VM; what was kept back is counted in the next one. Ten report files a project. A "guest" verdict gets a report, and so does "silent"; an app's silence has the watchdog's. One hang gets one report from this check, also if it goes from one of the two verdicts to the other. One that can't be written is logged and tried again at the next check, three times in all.
- **Not logged:** each good answer, and "can't tell" unless the agent gave an error. An error has a line of its own. A daily line has the counts and the slowest answer, to check the 30 s against.
- **Turning it off:** `sudo touch /var/jkbase/disk-health-off` (the server's data directory). From the next round, usually a few seconds later, no VM is asked; questions on their way go on to their end, about a minute. What is there doesn't matter, only that something is. An error on looking for it also turns the check off; no answer in time, as while the host's disk hangs, leaves it as it was, and on at the server's start. `sudo rm /var/jkbase/disk-health-off` turns it on again, and every running VM is then asked within about six minutes of the log line "turned on again", which may come about a minute after the `rm`, or some minutes if a report or steps were under way; a line says that it waits. A VM that still hangs then gets a second line and report, and one that recovered meanwhile gets no "well again" line. Each change is logged once, and neither takes a restart. Off, no step is taken either, nor the second after the first, and no mail VM is restarted for its disk; a pause that has begun ends as always. A VM that had its steps, recovered while the check was off and hangs again before its next good answer gets no others: it counts as the same hang. It is the switch of the five-minute check only: a move for a copy asks its VM all the same, as its copy counts only with an answer. The moves have the brake.

## 7. Tests and order of work

Unit: every row of the verdict and copy tables; an old agent; a VM replaced between question and answer; the limits; that no verdict but "guest" reaches step 1 or 2 and none a restart; that a VM that changed isn't touched, and none stays paused. On the KVM test host, one pass each:

- **Host hangs:** the VM's image on a filesystem over dm (as `onbox/jailed/slow.rs`), `dmsetup suspend` under a steady writer, 3 minutes, resume. Expected: "host", no step, no restart, and the guest goes on. Idle, the guest may well say "well": the test says so too.
- **Slow:** `dm-delay` at 50 ms to 3 s per request, with a database replaying its log after a kill and one compacting. Expected: "well", "slow" or "host", never "guest", and not "can't tell", which would show nothing.
- **Guest hangs:** `fsfreeze` of the data disk inside the test's guest: writes hang, the host is idle. Expected: "guest"; with a busy loop in the guest too, "slow"; with the loop alone, "well". Frozen it gets step 1, and on a copy's device step 2 as well: the copy is void, the VM on its loop and not restarted. With step 3: then a restart; confirmed writes are there. Thawed after step 1: no restart.
- **Moves:** many round trips under steady writes, idle and busy, both ways, with the question after each.

| PR | What | Safe by itself, because |
|---|---|---|
| 1 | Agent: the answer | It answers from memory and decides nothing |
| 2 | Server: signals, verdict, the check every 5 minutes, the count of what the strict rule for databases would have done, **logs and reports only** | It acts on nothing |
| 3 | Moves: baseline, look after, void, no second move, the brake | It can only lead to fewer copies and fewer moves there. The way back asks nobody. Once the reading ends it waits no later than 40 s after the move |
| 4 | Steps 1 and 2 | Only after "guest"; both are what a copy does anyway. No restart, and the watchdog, the keeper and the databases' rule act as before |
| 5 | Apps: step 3 for a disk hang, one VM only, after the look at the host | The watchdog's limits, and never while the host's disk hangs |
| 6 | Mail keeper: `DiskHangs`, after the look at the host. Built before PR 5, which it doesn't need | The keeper's own pace |
| 7 | Databases: engine asked, would-have count, owner's line; step 3 by a switch that is off | Reports only |

## Decided

1. **An app is restarted** if its disk hangs, within the watchdog's limits.
2. **A dedicated database VM is only reported at first;** the strict rule follows after a month without a false verdict.
3. **Owners are told of each restart and hang in the app's log,** by e-mail only for a database.
4. **An agent that can't tell of its disk stops no copy.** "Can't tell" is not a hang: its VM is moved as before, and only silence or a hang after the move voids the copy. First it was to be copied only asleep, which would have ended the copies of every VM that boots seldom until it does. A VM whose answer is slow, or whose host's disk hangs, isn't moved then.
5. **A void copy means a night without one.**
