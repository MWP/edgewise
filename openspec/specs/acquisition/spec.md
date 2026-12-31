# acquisition Specification

## Purpose
Runs a capture from a selected device into memory, reports its progress and state, and keeps whatever data was captured when a device fails.

## Requirements

### Requirement: Start a capture
Starting a capture SHALL take a device id, a sample rate, a sample limit (0 meaning run until stopped), optional trigger terms, a pre-trigger fraction (default 0.1) used when there is a sample limit, and a pre-trigger time in seconds (default 0.1) used when there is none. Starting SHALL stop any capture already running, and SHALL replace the current capture with a new, empty one sized to the device's channel count.

#### Scenario: Unknown device
- **WHEN** a capture is started with a device id that matches no driver
- **THEN** the start fails with "Unknown device <id>"

#### Scenario: New capture replaces old
- **WHEN** a capture is started while previous data is shown
- **THEN** the previous data is discarded and the capture id increases

#### Scenario: Pre-trigger time omitted
- **WHEN** a triggered capture with no sample limit is started without a pre-trigger time
- **THEN** it keeps 100 ms of signal before the trigger, within the memory cap

### Requirement: Acquisition states
The acquisition SHALL report exactly one of these states: `idle` (nothing captured since launch or since the capture was cleared), `starting` (device opening), `waiting` (armed, waiting for a trigger), `running` (samples being stored), `done` (finished or stopped), or `error` (the device failed).

#### Scenario: Untriggered capture
- **WHEN** a capture without trigger terms receives its first data
- **THEN** the state becomes `running`

#### Scenario: Triggered capture
- **WHEN** a capture with trigger terms receives its first data
- **THEN** the state becomes `waiting`, and becomes `running` when the trigger fires

### Requirement: Sample limit
With a non-zero sample limit, the capture SHALL store exactly that many samples and then finish in state `done`. With a limit of 0, the capture SHALL run until stopped.

#### Scenario: Limit reached
- **WHEN** a capture with a limit of N samples has stored N samples
- **THEN** acquisition ends and the state is `done` with N samples

### Requirement: Stop a capture
Stopping SHALL end the acquisition, wait for the device to release, keep all samples captured so far, and leave the state `done`. Closing the last window SHALL also stop any running capture.

#### Scenario: Stop during an open-ended capture
- **WHEN** the user stops a capture that has no sample limit
- **THEN** the captured samples remain viewable and the state is `done`

### Requirement: Status reporting
The system SHALL report, on request: the state, a progress or error message, the number of stored samples, the sample rate, the channel count, the trigger sample position if any, a capture id that changes whenever the capture is replaced, whether any decoder is busy, and a decode generation counter that increases each time a decode completes.

#### Scenario: Live sample count
- **WHEN** status is requested repeatedly during a running capture
- **THEN** the sample count increases between requests

### Requirement: Keep data on device failure
If an FX2 board or a sigrok device stops sending data for 1 second after it has started sending, or is disconnected, the acquisition SHALL end in state `error` with a message, and the samples captured so far SHALL be kept.

#### Scenario: Device stalls
- **WHEN** an FX2 board stops streaming mid-capture
- **THEN** the state is `error`, the message says "Device stopped sending after <n> samples", notes that captured data was kept, and suggests another cable, USB port or a lower sample rate

#### Scenario: Device unplugged
- **WHEN** the board is unplugged during a capture
- **THEN** the state is `error` with the message "Device disconnected" and the captured samples remain

#### Scenario: Sigrok device goes silent
- **WHEN** a sigrok device has sent samples and then sends nothing for 1 second
- **THEN** `sigrok-cli` is ended, the state is `error`, the message says "Device stopped sending after <n> samples" and notes that captured data was kept, and the captured samples remain viewable

#### Scenario: Sigrok device unplugged
- **WHEN** a sigrok device is unplugged during a capture
- **THEN** the state is `error` with a message and the captured samples remain viewable

### Requirement: Channel storage
The system SHALL store up to 64 digital channels, one bit per channel per sample, packing samples into 1, 2, 4, or 8 bytes (`unitsize`) according to channel count with zero extra per-sample or mipmap memory overhead for 8-channel and 16-channel captures. Samples SHALL be addressable by index from 0 to the stored count minus one.

#### Scenario: 16-channel device
- **WHEN** a 16-channel board is captured
- **THEN** all 16 channels are stored with `unitsize = 2` and displayed

#### Scenario: 32-channel and 64-channel captures
- **WHEN** a 24-, 32-, or 64-channel capture is stored
- **THEN** all channels are stored with `unitsize` of 4 (for 17–32 channels) or 8 (for 33–64 channels), with full summary trees, edge search, triggers, and scrollable rendering

### Requirement: Clear a capture
Clearing SHALL discard the current capture's samples, replace it with an empty capture, set the state to `idle` with no message, and change the capture id. Clearing SHALL NOT start a capture or open a device. It SHALL be ignored while a capture is `starting`, `waiting` or `running`.

#### Scenario: Clear after a finished capture
- **WHEN** a capture has finished in state `done` with samples, and it is cleared
- **THEN** the state is `idle`, the sample count is 0, the capture id has increased, and no device is opened

#### Scenario: Clear after a device failure
- **WHEN** a capture ended in state `error` with samples kept, and it is cleared
- **THEN** the state is `idle` with no message and the sample count is 0

#### Scenario: Clear during a capture
- **WHEN** clearing is requested while a capture is running
- **THEN** nothing changes and the capture keeps running

### Requirement: Mixed-signal analog channel storage and persistence
The system SHALL support synchronized chunked `f32` analog channels with per-chunk 4-level min/max mipmap summary trees alongside digital captures. Analog channel metadata and raw little-endian `f32` chunks (`total analog`, `analog<n>`, `analog-1-<ch>-<chunk>`) SHALL round-trip cleanly in sigrok v2 `.sr` archives, and the Demo device SHALL stream synchronized analog waveforms alongside its digital channels.

#### Scenario: Mixed-signal demo capture
- **WHEN** the user captures from the Demo device
- **THEN** synchronized analog channels (`A0 (RC)` and `A1 (Sine)`) are acquired alongside the 8 digital channels and exposed in `status.analogChannels`

#### Scenario: Sigrok session analog round trip
- **WHEN** a mixed-signal capture with analog channels is saved as `.sr` and reopened
- **THEN** all analog channel names, sample counts, and `f32` sample values are preserved identically

### Requirement: Separate analog sample rate
Analog channels SHALL be able to have a sample rate of their own, lower or higher than the digital one of their device. Their samples SHALL be placed by time in the waveform view, in cursor readouts and measurements, when a trigger, the pre-trigger share or the sample limit cuts the capture, and in captures from several devices. A `.sr` file SHALL keep the analog samples at their own rate, with their timing in an `edgewise-analog.json` entry that is left out when both rates are the same.

#### Scenario: Triggered capture with two rates
- **WHEN** a capture with digital at 20 MS/s and analog at 12.5 MS/s ends after a trigger with half its samples before it
- **THEN** analog and digital edges of the same signal line up over the whole capture

#### Scenario: Saved and reopened
- **WHEN** such a capture is saved as `.sr` and reopened
- **THEN** the analog samples have the same values and times

### Requirement: Channels that were not recorded
A capture SHALL know which digital channels its devices recorded. The others SHALL have no row and count neither in the overview nor in statistics, protocol detection, comparisons, contracts and pipelines. Before there is a capture, channels that are switched off SHALL have no row either.

#### Scenario: Two of eight channels
- **WHEN** only D0 and D7 are recorded
- **THEN** the view shows D0 and D7, and the statistics list only those two

### Requirement: Captures end before memory runs out
A streaming capture SHALL be limited by the computer's memory, not by a smaller fixed amount. When less than a reserve is left available (a sixteenth of the memory, between 1 and 4 GiB, or `EDGEWISE_MEMORY_RESERVE_MB`), the system SHALL stop the capture, keep everything recorded and tell the user why it stopped.

#### Scenario: Until stopped, for too long
- **WHEN** an "Until stopped" capture leaves less available memory than the reserve
- **THEN** the capture ends in state `done` with all its samples, and a notice says that memory was running out

### Requirement: Devices with their own memory and trigger
A device that records into its own memory with its own trigger, like an oscilloscope, SHALL be asked for one block of samples at a time. It SHALL record the chosen duration, or as much as its memory holds, with the chosen share before the trigger. Settings it can't do SHALL be refused with a message before the previous capture is replaced. Durations SHALL be offered from 1 µs up to its memory. Stopping while it waits for its trigger SHALL end the capture without samples. When it records together with other devices, it SHALL be opened and set up first, and no device SHALL keep samples or trigger before that is done.

#### Scenario: Trigger in the device's memory
- **WHEN** the demo oscilloscope records 1 ms at 5 MS/s with a pre-trigger share of 10 % and a trigger on an analog level
- **THEN** the capture has 5,000 samples and its trigger at sample 500

#### Scenario: Slow to set up
- **WHEN** a device that takes 3 s to set up records together with one whose trigger condition is met all the time
- **THEN** the trigger counts after those 3 s, and both recordings hold it

#### Scenario: Longer than the memory
- **WHEN** more samples are requested from the engine than the memory holds
- **THEN** the start fails and names the most it can record

### Requirement: Repeated captures
For a single device that records into its own memory, a Repeat switch next to Start SHALL make it capture again and again until stopped. Each finished capture SHALL replace the one before as a whole, and the view, markers and channel settings SHALL stay as they are. Status SHALL count the captures. Waiting for a trigger SHALL be shown once it takes longer than half a second, with the last capture still there.

Settings changed during the run SHALL apply from the next capture on, also when the current one is waiting for its trigger. Settings the device can't do SHALL be reported, and the run SHALL go on with the previous ones. With several devices, or with a streaming one, Repeat SHALL NOT be offered and the engine SHALL refuse it.

#### Scenario: Range changed while repeating
- **WHEN** the range of an input is changed during a repeating run
- **THEN** the run continues and the next captures use the new range

#### Scenario: No trigger any more
- **WHEN** the trigger level is moved above the signal during a repeating run
- **THEN** the state becomes `waiting` and the last finished capture stays on screen

### Requirement: Captures from several devices
The system SHALL record from two to four different devices at the same time, each at its own sample rate and with its own sample limit and logic threshold. All devices SHALL be opened before the previous capture is replaced; if one can't be opened, or is given twice, the start SHALL fail with a message naming it. Nothing SHALL be kept until every streaming device delivers samples. A streaming device that delivers nothing within 10 seconds of the first one SHALL be left out with a message.

The capture SHALL count as running while any device is, and stopping SHALL stop all of them. Status SHALL report name, state, message, sample count, sample rate, channel count and place on the time axis for each device.

#### Scenario: Different sample rates
- **WHEN** a device at 20 MHz and one at 2 MHz record together for 0.2 s
- **THEN** the first holds 4,000,000 samples and the second 400,000

#### Scenario: One device fails
- **WHEN** one of the devices is unplugged during the capture
- **THEN** its samples up to then are kept, the other devices carry on, and the notice names the failed device

#### Scenario: Device with a small memory
- **WHEN** a device that fills its own memory first records together with a streaming one
- **THEN** it starts when the streaming device's samples are first kept, and its recording ends early

#### Scenario: Oscilloscope with its own trigger
- **WHEN** a device with its own memory and trigger records together with a streaming one, and its trigger comes
- **THEN** the streaming device's capture starts at that moment too, as nearly as the computer learns of it

#### Scenario: Another device triggers first
- **WHEN** a streaming device's trigger comes while such a device has no trigger set or still waits for its own
- **THEN** it records from then on until its memory or the chosen duration is full

### Requirement: Common time axis
Recordings from several devices SHALL share one time axis that counts samples of the fastest device, or of the first of them if several are equally fast, from the earliest sample recorded. Until the user aligns them, devices SHALL be placed by the time their samples arrived at the computer. Channel numbers SHALL be 64 × device + channel, and analog channel numbers 16 × device + channel, so those of the first device are the same as without other devices.

#### Scenario: Slower device started first
- **WHEN** the slower device began recording before the fastest one
- **THEN** the axis starts at the slower device's first sample and no position is negative
