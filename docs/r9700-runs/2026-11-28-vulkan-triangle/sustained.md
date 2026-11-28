# Sustained interpolated Vulkan triangle on the R9700

Hostkey built the Linux and FreeBSD 16.0 application binaries at `9330d6a49`. Only the application and its checksum changed in the accepted guest kit. The native ICD was `5830e92cf` (installed SHA-256 `d920f7bb8d17605291554212a89c92d1d7d2329e86c1ad69eee4dd7a9d1eda39`). RADV and the two-vCPU KVM guest each had host CPU affinity to cores 2 and 3. The Linux shader disk cache was disabled with a separate empty directory per launch. GPU clocks remained dynamic.

Each fresh process created a pipeline, then issued 10 warmups and 10,000 measured repetitions on one connection. Each repetition submitted the same 8×8 interpolated draw and image-to-buffer copy and waited for completion. The client buffered all timings until after the loop. Each process compared its final 256-byte RGBA8 frame to the frozen CPU reference. [Benchmark source](../../../atrium-vk-icd/examples/offscreen/triangle.rs) · [All 60,066 timing records, compressed CSV](sustained-timings.csv.gz)

| Clean application measurement, three launches per arm | Linux RADV | Atrium guest |
|---|---:|---:|
| First 100 measured draws, median¹ | 42.90 µs | 74.19 µs |
| Draw indices 1,000–10,009, median¹ | 42.57 µs | 503.59 µs |
| Same steady interval, pooled p95 | 50.45 µs | 543.08 µs |
| Complete loop, median wall-clock draws/s | 23,049 | 2,026 |
| First pipeline creation, median | 807.01 µs | 554.76 µs |

¹ Median of the three process medians, the definition used for the earlier 1.75× comparison. The early guest/RADV ratio was 1.73×. It reached 11.83× in the steady interval. The full-loop throughput includes the initial burst. The reciprocal of the mean timed steady draw was 23,246/s for RADV and 1,985/s for Atrium (median process rates).

All six frames had SHA-256 `00a88b021dae21bcd332499ba66de8cd01df1ec48f8925d01fb700fc5fa2df3d`. Each native worker returned 10,010 ordered graphics fences. Of the 30,030 retirements, 30,002 completed by interrupt and 28 by poll (10, 5 and 13 polls per run). All corresponding interrupts were routed. The queue recorded zero faults and zero hangs. The complete clean capture is `~/src/vaahana/target/atrium-hostkey-amd64/sustained/sustained-pair-cmfghigf`.

## What changes after the burst

The matched diagnostic client added one clock read between `vkQueueSubmit` and `vkDeviceWaitIdle` and ran 10 + 1,024 draws per launch. The guest service trace counted one incoming render record between each pair of submissions. With the per-connection 256-record burst and 2,000-record/s refill, the service-only trace first slept at index 312. Wider tracing moved the first sleep to 324. Neither trace saw an admission sleep in indices 10–109. Both saw exactly one per draw throughout indices 500–1,033. At indices 934–1,033 the service-only trace measured a median sleep of 374.14 µs within 506.71 µs end-to-end. The wider trace measured 362.64 µs within 506.02 µs. That explains the roughly 0.5 ms sustained interval. [Service-only trace](sustained-r9700-trace-2.csv.gz) · [Service, app and worker trace](sustained-r9700-trace-3.csv.gz)

## Where the early gap occurs

In the diagnostic launch without kernel tracing, the guest's first 100 measured draws spent a median 73.43 µs in queue submit and 0.04 µs in device wait-idle. The checked native path synchronously waits for the R9700 fence inside Fresco and returns through its worker to the ICD. RADV returned from submit in 7.71–7.73 µs in its two runs without kernel tracing and spent 25.74–34.83 µs in wait-idle. Both applications waited for the same draw and copy to finish.

| Early per-draw median in instrumented runs | Time |
|---|---:|
| Guest, client submit+wait (Fresco-only ktrace) | 83.23 µs |
| Guest, Fresco request received to reply sent | 70.29 µs |
| Guest, sync-object wait inside Fresco | 51.83 µs |
| Guest, queue-submit ioctl inside Fresco | 0.76 µs |
| Guest, per-draw client duration outside the Fresco interval | 12.81 µs |
| RADV, client submit+wait (Linux kernel trace) | 50.73 µs |
| RADV, command submission ioctl | 8 µs |
| RADV, timeline wait ioctl | 39 µs |
| RADV, per-draw client duration outside those two ioctls | 4.48 µs |

The early excess occurs on a synchronous path that crosses the app, worker and Fresco, and in a longer observed completion wait. Fresco also clears the target, writes the command buffer, reads the 64×64 backing surface and packs the 8×8 result on this path. In the service-only trace, the buffer-write ioctls together took a median 2.62 µs per draw and the buffer-read ioctl took 0.99 µs. In the wider trace the app and worker were both awaiting replies during the same service interval. Their blocked times overlap. On Linux the scheduler-to-signaled fence interval was 38 µs. These intervals include software and scheduling, and the two kernels expose different boundaries. The 83.23 µs service-only trace and 99.93 µs wider trace also perturb the guest compared with 73.48 µs in the diagnostic control. A precise decomposition of the uninstrumented 31 µs gap into IPC, vCPU wake and GPU execution would need lower-overhead synchronized markers. [Linux per-draw trace](sustained-radv-trace-3.csv.gz) · [Guest render implementation](../../../atrium-gpu-app/src/session/graphics.rs)

The wider trace also matched app, worker and service socket boundaries on each draw. Its early 108.0 µs mean splits into 12.6 µs from app send to service receive, 75.6 µs inside the service before sending its reply, 13.7 µs from reply start to app receive completion and 6.1 µs elsewhere inside the timed API calls. These intervals are disjoint. Their relative sizes are evidence for the synchronous service and fence costs. Kernel tracing increased the early guest mean from 84.5 to 108.1 µs and the RADV mean from 36.6–43.6 to 53.6 µs. [Matched app-to-service and reply boundaries](sustained-ipc-trace.csv.gz)

After the diagnostic run the guest released the card, unloaded the modules and powered off. Ubuntu restored `03:00.0` to `amdgpu` and `03:00.1` to `snd_hda_intel`. Both overrides were clear, all four bridges used `pcieport`, and there were zero open consumers or VFIO group nodes. The disposable disk was removed and the common flock retested free at 23:49:45 IST. Raw traces, logs, frames, installed hashes and cleanup transcripts are under `~/src/vaahana/target/atrium-hostkey-amd64/sustained/trace-pair-dzd01bnk`.
