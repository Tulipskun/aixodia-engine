# AIxodia Direct P2P — Implementation Tasks

อัปเดต: 2026-12-12  
ขอบเขต: ตรวจสถานะจาก GitHub ปัจจุบัน แล้ววางแผนปรับปรุงการเชื่อมต่อ Android App ↔ Engine  
Repository หลัก: `Tulipskun/aixodia-engine`  
Repository ฝั่ง Android ที่ตรวจประกอบ: `Tulipskun/aixodia-app`

## 1. เป้าหมายและข้อกำหนดที่ห้ามเปลี่ยน

- [ ] ให้ App เปิดการเชื่อมต่อ WSS กับ Engine ก่อนเสมอ เพื่อยืนยัน session, ส่ง signaling และเป็น fallback
- [ ] หลัง WSS พร้อมแล้ว ให้พยายามสร้าง Direct P2P โดยอัตโนมัติ
- [ ] เมื่อ Direct P2P ผ่านการทดสอบจริงแล้ว ให้ย้าย application data ไปใช้ P2P
- [ ] หาก P2P ต่อไม่ได้หรือหลุด ให้ส่งข้อมูลผ่าน WSS ต่อได้ทันที โดยไม่ทำให้ session หรือ stream สูญหาย
- [ ] เมื่อ P2P กลับมาใช้งานได้ ให้สลับกลับไป P2P โดยไม่ต้องเริ่ม session ใหม่
- [ ] ห้ามใช้ TURN, TURNS, DERP, Peer Relay หรือบริการ Relay ภายนอกทุกกรณี
- [ ] ใช้ STUN เพื่อค้นหา public endpoint เท่านั้น ไม่ใช้ STUN เป็น data transport
- [ ] ไม่สร้าง signaling URL แยก: ใช้ authenticated `/room` WSS ที่มีอยู่
- [ ] ไม่เพิ่ม dependency ใหม่โดยไม่ได้รับอนุมัติ
- [ ] ไม่เปลี่ยนไปใช้ tunnel หรือ relay ตัวอื่นเพื่อแก้ปัญหา NAT โดยพลการ
- [ ] ขอบเขต implementation คือ Engine และ Android App; ไม่แก้ Web/Workers เว้นแต่พบ dependency ที่จำเป็นและได้รับอนุมัติ

**คำจำกัดความ:** “ไม่มี Relay” ในแผนนี้หมายถึงไม่มี TURN/DERP/Peer Relay หรือ server ภายนอกที่รับส่งแพ็กเก็ตแทน Peer ส่วน WSS ที่เชื่อมกับ Engine ยังคงเป็น signaling และ fallback ตามที่กำหนดไว้ หาก WSS fallback ใช้งานอยู่ ข้อมูลในช่วง fallback จะผ่าน Engine ไม่ใช่ Direct P2P

## 2. สถานะจริงที่ตรวจพบใน GitHub

### 2.1 Repository และ revision

| Repository | Branch | ล่าสุดที่ตรวจพบ | หมายเหตุ |
|---|---|---|---|
| `Tulipskun/aixodia-engine` | `main` | `138c632` — ปรับ UDP proved window เป็น 15 วินาที | มี Direct UDP, WebRTC และ WSS |
| `Tulipskun/aixodia-app` | `main` | `fdf578d` — ปรับ UDP proved window / ping | มี RoomClient, UDP และ WebRTC ผ่าน WebView |

ไม่มีไฟล์ `task.md`, `TASK.md` หรือ `tasks/task.md` ใน root/path ที่ตรวจ จึงสร้างแผนนี้เป็นไฟล์ใหม่

### 2.2 Engine: สิ่งที่มีอยู่แล้ว

- [x] มี `/room` WebSocket ที่ผ่าน authentication ใน `crates/aixodia-relay/src/lib.rs`
- [x] WSS ใช้เป็น session/control/signaling และส่ง application packet ได้เมื่อ Direct path ยังไม่พร้อม
- [x] มี `aixodia-p2p` ใน `crates/aixodia-p2p/src/peer.rs` ใช้ WebRTC DataChannel
- [x] Engine เป็น WebRTC answerer; รับ SDP offer และ ICE candidates ผ่าน room socket
- [x] ค่า ICE server เริ่มต้นใน `default_ice_servers()` เป็น STUN-only
- [x] มี test `default_ice_uses_only_stun` ป้องกันการใส่ TURN ใน default config
- [x] มี Direct UDP ใน `crates/aixodia-relay/src/udp.rs` ใช้ UDP port 40241, STUN mapping และ ChaCha20-Poly1305
- [x] Engine ประกาศ UDP endpoint ผ่าน `udp_endpoint` control message
- [x] มี probe/heartbeat เพื่อตรวจว่า Direct path ยังใช้งานได้
- [x] มี sequence, ACK, pending journal และ replay packet เมื่อเปลี่ยนกลับ WSS
- [x] `crates/aixodia-relay/src/link.rs` เลือกส่งข้อมูลตามลำดับปัจจุบัน: Direct UDP → WebRTC DataChannel → WSS
- [x] Direct UDP และ WebRTC มีการ suspend/re-probe เพื่อพยายามกู้ Direct path โดยไม่ปิด session ทันที

### 2.3 Android App: สิ่งที่มีอยู่แล้ว

- [x] `RoomClient.kt` เปิด authenticated WebSocket ไปยัง `/room` ก่อน และรอ room hello
- [x] App รับ `udp_endpoint` แล้วเปิด UDP socket เพื่อเริ่ม HELLO/ACK
- [x] App ใช้ ChaCha20-Poly1305 และ key derivation ที่สอดคล้องกับ Engine
- [x] `room.html` สร้าง RTCPeerConnection และ DataChannel ผ่าน WebView
- [x] App ใช้ STUN-only ใน WebRTC
- [x] App ส่ง signaling (offer/ICE/answer) ผ่าน room WebSocket
- [x] App มี per-channel state, ACK/reorder, pending journal และ direct-channel status
- [x] ล่าสุด App ปรับ UDP ping เป็นทุก 2 วินาที และ proved window เป็น 15 วินาทีให้ตรงกับ Engine

### 2.4 ความไม่ตรงกันของเอกสาร

- [ ] แก้ `README.md` ของ Engine: ตอนท้ายยังระบุว่าไม่มี P2P/WebRTC/TURN path ทั้งที่ source มี P2P แล้ว
- [ ] ตรวจ `handoff.md` และเอกสารเก่า: มีรายละเอียด architecture/signaling จาก implementation รุ่นก่อน ซึ่งอาจไม่ตรงกับ `/room` ปัจจุบัน
- [ ] แก้ README/เอกสารของ App เฉพาะส่วนที่ยังอธิบาย terminal/room ว่าเป็น Named Tunnel อย่างเดียว
- [ ] ระบุให้ชัดว่า crate ชื่อ `aixodia-relay` เป็น room multiplexer + WSS fallback ไม่ใช่การใช้ TURN/DERP ภายนอก

## 3. ปัญหาและความเสี่ยงที่ต้องจัดการ

### P0 — ตรวจสอบ Direct UDP port probing

ปัจจุบัน `crates/aixodia-relay/src/udp.rs` ใช้ `spawn_probe()` สร้างช่วง port offset ครอบคลุมเกือบทั้ง 65,535 ports และวนส่ง HELLO เป็นชุด ชุดละ 64 datagrams โดยหน่วงประมาณ 5 ms ระหว่างรอบ เมื่อยังไม่ prove เส้นทาง นี่เป็นการ port-spray ที่มีอัตราส่งสูงและอาจสร้าง traffic จำนวนมาก

- [ ] วัดอัตราส่งจริง (packets/s, bandwidth, CPU) และเวลาที่ใช้ต่อรอบ
- [ ] ออกแบบใหม่ให้มีขอบเขตจำนวน probe, rate limit, backoff และ cancellation ที่ชัดเจน
- [ ] ห้าม sweep พอร์ตทั้งช่วงโดยไม่มีเพดาน
- [ ] ใช้ candidate/endpoint ที่ตรวจสอบได้ก่อน และใช้ ICE connectivity checks เป็นกลไกหลักสำหรับ WebRTC
- [ ] เพิ่ม test ว่า probe ไม่เกิน budget ที่กำหนด และหยุดเมื่อ peer prove หรือ session หมดอายุ
- [ ] ตรวจว่า probe ไม่ส่งไปยัง IP อื่นนอก endpoint ที่ได้จาก signaling/STUN

### P0 — ตรวจความปลอดภัยของ custom UDP protocol

- [ ] ตรวจ nonce generation และป้องกัน replay ของ datagram; ปัจจุบันใช้ nonce แบบสุ่ม แต่ยังไม่เห็น replay window ใน receive path
- [ ] ตรวจ key derivation จาก session token; ประเมินการใช้ HKDF พร้อม session context แทนการ hash token ตรง ๆ โดยไม่เพิ่ม dependency หากไม่จำเป็น
- [ ] ผูก datagram กับ session generation และ channel ให้ชัดเจน
- [ ] จำกัดขนาด datagram ให้สอดคล้องกับ MTU จริง หลีกเลี่ยง UDP datagram ขนาดใหญ่ระดับ 64 KiB
- [ ] ทดสอบ packet duplication, replay, reordering, forged source, stale session และ token rotation
- [ ] ยืนยันว่า endpoint จะถูกเรียนรู้หลัง authentication ผ่านเท่านั้น

### P1 — แก้ STUN endpoint discovery และ IPv6

- [ ] ตรวจกรณี STUN timeout: ปัจจุบัน Engine fallback ไปใช้ local address จาก socket ที่ bind กับ `0.0.0.0`; ห้ามประกาศ `0.0.0.0` เป็น public endpoint
- [ ] แยก public IPv4, local IPv4 และ IPv6 candidate ให้ชัดเจน
- [ ] เพิ่ม IPv6 Direct เมื่อทั้งสองฝั่งมี global IPv6 ที่ route ถึงกันได้
- [ ] รองรับ NAT rebinding / network handover ของ Android โดย refresh endpoint และ re-probe ได้
- [ ] ตรวจ NAT behavior ที่รองรับจริง โดยไม่รับประกันว่า symmetric NAT/CGNAT ทุกแบบจะเจาะผ่านได้
- [ ] STUN server ต้องเป็น configurable หรือมีวิธีเปลี่ยน endpoint โดยไม่เพิ่ม TURN

### P1 — ทำ transport state machine ให้ชัดเจน

- [ ] กำหนด state ที่ใช้ร่วมกันทั้ง App และ Engine: `WSS_CONNECTED`, `P2P_PROBING`, `P2P_ACTIVE`, `P2P_SUSPENDED`, `WSS_FALLBACK`, `CLOSED`
- [ ] WSS ต้องพร้อมก่อนเริ่ม P2P และต้องคงอยู่เพื่อ signaling/control/fallback
- [ ] สลับไป P2P เมื่อผ่าน bidirectional proof/heartbeat ไม่ใช่แค่ ICE connected หรือ DataChannel open
- [ ] เมื่อ P2P ไม่ตอบสนอง ให้หยุดส่งข้อมูลทาง P2P ทันทีและกลับ WSS โดยไม่ reset sequence
- [ ] เมื่อ P2P ฟื้น ให้สลับกลับโดยไม่ทำ packet ซ้ำหรือทำ packet หาย
- [ ] ใช้ transport policy เดียวกันทั้งสี่ channel: `rpc`, `term`, `screen`, `files`; อนุญาตให้ตั้ง reliability ต่างกันตามชนิดข้อมูล
- [ ] ระบุชัดว่า Direct UDP เป็นเส้นทางหลักและ WebRTC เป็น Direct alternative หรือกลับกัน พร้อมเหตุผลและผล benchmark; ห้ามปล่อยให้ priority แตกต่างกันระหว่าง App/Engine
- [ ] เพิ่ม telemetry สำหรับ active path, RTT, loss, bytes, last proof และ fallback reason โดยไม่เก็บ heartbeat ลง D1/KV

### P1 — แก้ความเสถียรของ session และ multi-device

- [ ] ทบทวนข้อจำกัดปัจจุบันที่ Engine รับ room session ได้ทีละเครื่อง และปฏิเสธ newcomer ในช่วง 30 วินาทีแรก
- [ ] กำหนด behavior ที่ต้องการเมื่อเปิด App หลายเครื่องพร้อมกัน ก่อนเปลี่ยน shared UDP socket/session routing
- [ ] ตรวจ generation guard ของ `direct_routes` ป้องกัน session เก่าล้าง route ของ session ใหม่
- [ ] ทดสอบ reconnect หลัง App ถูก background, process ถูก kill, Wi-Fi ↔ mobile data และ IP/port เปลี่ยน
- [ ] ตรวจ cleanup ของ WebRTC PeerConnection, DataChannel, UDP socket, task และ cancellation token ทุกกรณี

### P2 — จัดการ tunnel และ configuration ให้ตรงกับทิศทางปัจจุบัน

- [ ] ลบ Named Tunnel mode ตามข้อกำหนดล่าสุด และลบ UI/CLI/config/documentation ที่มีไว้เฉพาะ Named Tunnel
- [ ] ตรวจว่า Quick Tunnel ยังจำเป็นหรือไม่; ห้ามคงไว้โดยอัตโนมัติหากขัดกับเป้าหมายที่ไม่ใช้ tunnel
- [ ] เอา `CF_TOKEN` และ Cloudflare-specific runtime dependency ออกเมื่อยืนยันแล้วว่าไม่มี feature ที่ยังต้องใช้
- [ ] ไม่สร้าง `AIXODIA_P2P_SIGNAL_URL`; ใช้ `/room` WSS เดิมเป็น signaling
- [ ] ก่อนลบ gateway/tunnel ต้องกำหนดวิธีให้ App เข้าถึง WSS จากเครือข่ายภายนอก (เช่น public IPv6 หรือ public endpoint ที่ผู้ใช้จัดเตรียม) และทดสอบจริง
- [ ] ห้ามแทน Named Tunnel ด้วย TURN, DERP, proxy relay หรือ tunnel provider รายอื่นโดยไม่ได้รับอนุมัติ
- [ ] แก้ README, install script, launcher, config parser และ tests ให้สอดคล้องกัน

## 4. ลำดับดำเนินงาน

### Phase 1 — Establish baseline

- [ ] อ่านไฟล์เต็มก่อนแก้ตาม AGENTS.md
- [ ] บันทึก commit SHA ของ Engine และ App ที่ใช้ทดสอบ
- [ ] ตรวจ Cargo manifests/lockfile และ Android Gradle dependencies ปัจจุบัน
- [ ] รัน targeted tests ของ room, UDP, RTC และ App RoomClient ก่อนแก้
- [ ] สร้าง test matrix: LAN, IPv4 NAT, CGNAT, IPv6, UDP blocked, STUN unavailable, network handover

### Phase 2 — Stabilize current Direct UDP

- [ ] แก้ probe spray ให้มี rate/budget จำกัดและตรวจสอบได้
- [ ] แก้ STUN timeout/public endpoint handling
- [ ] เพิ่ม replay protection และ session binding
- [ ] ทำ App/Engine protocol constants และ heartbeat behavior ให้ตรงกัน
- [ ] เพิ่ม tests สำหรับ packet security, stale peer, session switch และ recovery
- [ ] ทดสอบ Direct UDP บนเครือข่ายจริงอย่างน้อย LAN และ mobile/CGNAT

### Phase 3 — Stabilize WebRTC Direct path

- [ ] ตรวจ ICE candidate gathering/trickle ทั้งสองฝั่ง
- [ ] ใช้ STUN-only; ปฏิเสธ configuration ที่มี `turn:` หรือ `turns:`
- [ ] ตรวจการสร้าง/ปิด DataChannel และการกู้ connection หลัง transient disconnect
- [ ] ตรวจ port-guessing ใน `rtc.rs` และ `room.html`; ลด/ลบ candidate spray ที่ซ้ำซ้อนกับ ICE checks
- [ ] ทดสอบ Direct WebRTC เมื่อ Direct UDP ใช้ไม่ได้
- [ ] ยืนยันว่าไม่มี relay candidate ถูกเลือกหรือส่งข้อมูลผ่าน TURN

### Phase 4 — Unify failover and transport selection

- [ ] ทำ state machine และ transport priority ให้ตรงกันทั้งสอง repository
- [ ] WSS connected → P2P probing → P2P active เมื่อ proof สำเร็จ
- [ ] P2P failure → WSS fallback โดย packet sequence/journal ยังต่อเนื่อง
- [ ] P2P recovery → switch กลับโดยไม่สร้าง duplicate/lost packet
- [ ] ทดสอบทุก channel และ concurrent streams
- [ ] เพิ่ม diagnostic output ที่บอกชัดว่าใช้งาน Direct UDP, WebRTC หรือ WSS อยู่

### Phase 5 — Remove obsolete tunnel mode and documentation drift

- [ ] ลบ Named Tunnel code/config/CLI ตามขอบเขตที่ยืนยัน
- [ ] ตัด Cloudflare token/dependency ที่ไม่เหลือผู้ใช้จริง
- [ ] รักษา LAN operation ให้ทำงานได้โดยไม่ต้องมี Cloudflare account/token
- [ ] ยืนยัน public WSS endpoint strategy ก่อนปิดเส้นทางที่ App ใช้อยู่
- [ ] อัปเดต README และ handoff ให้ตรงกับ implementation จริง

### Phase 6 — Final verification and delivery

- [ ] `cargo fmt --check`
- [ ] targeted Rust tests ของ `aixodia-relay` และ `aixodia-p2p`
- [ ] `cargo test --workspace`
- [ ] `cargo clippy --workspace --all-targets`
- [ ] Android `:app:compileDebugKotlin` และ `:app:testDebugUnitTest`
- [ ] ทดสอบ Engine ↔ App จริงบน LAN, IPv4 NAT/CGNAT และ IPv6 (ถ้ามี)
- [ ] ตรวจ packet capture ยืนยันว่าไม่มี TURN/DERP/Relay traffic
- [ ] ตรวจ log ยืนยันการเปลี่ยน WSS → P2P → WSS → P2P
- [ ] Commit → Push → Deploy/Release ตาม workflow ของแต่ละ repository
- [ ] ตรวจ release artifact และทดสอบติดตั้ง/เชื่อมต่อจริงก่อนรายงานเสร็จ

## 5. Acceptance Criteria

งานจะถือว่าเสร็จเมื่อครบทุกข้อ:

1. App เชื่อม WSS กับ Engine ก่อน และ signaling ใช้ `/room` เดิม
2. Direct UDP หรือ WebRTC สามารถเชื่อมต่อ peer-to-peer และส่งข้อมูลได้จริง โดยไม่ผ่าน server relay
3. ไม่มี TURN/TURNS/DERP/Peer Relay dependency, config หรือ code path ที่เปิดใช้งานได้
4. เมื่อ Direct P2P สำเร็จ application data ย้ายออกจาก WSS
5. เมื่อ Direct P2P ล้มเหลวหรือหลุด WSS รับช่วงต่อได้โดย session และ stream ไม่เสีย
6. เมื่อ Direct P2P ฟื้น ระบบสลับกลับได้โดยไม่มี packet loss/duplication ที่เกิดจากการเปลี่ยน transport
7. ไม่มี unbounded/full-range UDP port spray และมี rate limit ที่ทดสอบได้
8. IPv4/IPv6/STUN failure ถูกจัดการโดยไม่ประกาศ invalid endpoint
9. การเชื่อมต่อและ fallback แสดงสถานะ/เหตุผลที่ตรวจสอบได้
10. README, launcher, config และ source code อธิบาย architecture ตรงกัน

## 6. ข้อจำกัดที่ต้องยอมรับ

- Direct P2P แบบไม่มี Relay ไม่สามารถรับประกันว่าจะเชื่อมได้ทุก NAT/Firewall โดยเฉพาะ symmetric NAT, CGNAT บางรูปแบบ และเครือข่ายที่บล็อก UDP
- หาก Direct P2P ถูกบล็อก ระบบจะใช้ WSS fallback ตามข้อกำหนด; ในช่วงนั้นข้อมูลจะผ่าน Engine
- หากตัด tunnel ออก ต้องมีเส้นทาง network ที่ App เข้าถึง Engine WSS ได้ก่อน มิฉะนั้นจะไม่มี signaling/fallback สำหรับอุปกรณ์คนละเครือข่าย
- การมี WebRTC DataChannel และ custom Direct UDP พร้อมกันเพิ่มความซับซ้อน ต้องใช้ state machine และ test matrix เดียวกัน ไม่เพิ่ม transport ใหม่โดยไม่มีผลทดสอบรองรับ

## 7. Source files ที่ตรวจพบ

### Engine
- `crates/aixodia-relay/src/lib.rs` — authenticated `/room`, session lifetime, UDP endpoint announcement
- `crates/aixodia-relay/src/link.rs` — transport selection, packet journal, ACK/replay, failover
- `crates/aixodia-relay/src/udp.rs` — custom encrypted Direct UDP, STUN discovery, endpoint learning/probing
- `crates/aixodia-relay/src/rtc.rs` — WebRTC answerer, ICE candidate exchange, DataChannel proof
- `crates/aixodia-relay/src/wire.rs` — room control messages and packet format
- `crates/aixodia-p2p/src/peer.rs` — WebRTC peer, STUN-only default ICE configuration
- `crates/aixodia-engine/src/main.rs` — mounts room router and starts engine services
- `README.md`, `aixodia`, `install.sh` — user-facing gateway/tunnel behavior

### Android App
- `app/src/main/kotlin/com/tulipskun/aixodia/data/remote/RoomClient.kt` — WSS session, UDP transport and WebRTC signaling coordination
- `app/src/main/assets/room.html` — WebRTC peer/DataChannel implementation and ICE candidate handling
- `app/src/main/kotlin/com/tulipskun/aixodia/data/remote/WebViewRoomRtc.kt` — WebView bridge for WebRTC
- `app/src/main/kotlin/com/tulipskun/aixodia/data/remote/RoomWire.kt` — room packet framing
- `README.md`, `docs/P2P-PLAN.md` — documentation that must be reconciled with current source


## 8. เป้าหมายหลักฉบับปรับปรุง: ความเสถียรและประสิทธิภาพระดับ Tailscale SSH

เป้าหมายของงานนี้ไม่ใช่แค่ทำให้ P2P เชื่อมติดเป็นครั้งคราว แต่ต้องได้การเชื่อมต่อที่ **เสถียร ลื่นไหล และมี latency/throughput เทียบเท่าหรือดีกว่าการ SSH ผ่าน Tailscale Direct** โดยไม่ใช้ TURN, DERP, Peer Relay หรือ server relay สำหรับ P2P

### 8.1 Baseline และวิธีเปรียบเทียบ

ค่าที่มีอยู่ใน `result.md` คือ Tailscale Direct SSH latency ประมาณ **36 ms** (เป็น baseline เบื้องต้น ยังต้องวัดซ้ำภายใต้เงื่อนไขเดียวกัน)

- [ ] สร้าง benchmark ที่วัด App P2P และ Tailscale SSH จากโทรศัพท์เครื่องเดียวกัน ไปยัง Engine เครื่องเดียวกัน บนเครือข่ายเดียวกันและช่วงเวลาใกล้กัน
- [ ] วัด RTT median, p95, p99, jitter, packet loss, throughput upload/download, CPU และเวลาตั้งแต่ WSS connected จน P2P active
- [ ] ทดสอบทั้ง payload ขนาดเล็กสำหรับ RPC/interactive terminal และ payload ต่อเนื่อง/ขนาดใหญ่สำหรับ screen/files
- [ ] Benchmark ใช้รอบละ 2 นาทีต่อ transport และทำซ้ำ 2 รอบเมื่อจำเป็น; ระหว่างพัฒนาให้รันเฉพาะ smoke/stability ที่เกี่ยวข้อง ไม่ต้อง benchmark เต็มทุกครั้ง และรายงาน median/p95/p99 จากค่าที่วัดจริง
- [ ] ทดสอบ concurrent channels (rpc, term, screen, files) พร้อมกัน เพื่อดูผลเมื่อมี screen/file traffic
- [ ] ระบุ topology และเครือข่ายทุกครั้ง เช่น Wi-Fi, mobile data, IPv4/IPv6, NAT/CGNAT และ Engine provider
- [ ] แยกผล Direct P2P ออกจาก WSS fallback อย่างชัดเจน ห้ามนำ latency ของ fallback มาปะปนกับผล P2P

### 8.2 Performance acceptance target

ให้ใช้ baseline Tailscale Direct ที่วัดซ้ำได้ในรอบเดียวกันเป็นตัวเปรียบเทียบ ไม่ยึด 36 ms เป็นค่าคงที่ทุกเครือข่าย

- [ ] P2P RTT median ต้องไม่สูงกว่า Tailscale Direct SSH median เกิน 10%
- [ ] P2P RTT p95 ต้องไม่สูงกว่า Tailscale Direct SSH p95 เกิน 10%
- [ ] P2P jitter และ packet loss ต้องไม่แย่กว่า Tailscale Direct อย่างมีนัยสำคัญ; เป้าหมาย packet loss ไม่เกิน 0.5% ในการทดสอบ steady-state
- [ ] Throughput ของ P2P ต้องไม่น้อยกว่า 90% ของ Tailscale Direct ใน payload/ทิศทางเดียวกัน หรืออธิบายข้อจำกัดพร้อมผลวัด
- [ ] เมื่อ P2P active แล้ว RPC/terminal ต้องตอบสนองต่อเนื่อง แม้ screen/files กำลังส่งข้อมูล; ต้องไม่มี channel ใดค้าง WSS โดยไม่มีเหตุผลที่แสดงได้
- [ ] ทดสอบเป็นขั้น: smoke 30–60 วินาทีเพื่อยืนยัน bidirectional DATA/ACK; stability 3–5 นาทีเพื่อตรวจ RTT/loss/flapping; concurrent load 2–3 นาที; failover/recovery แบบบังคับตัด P2P; ทำ final soak 10 นาทีเพียงครั้งเดียวหลังขั้นก่อนหน้าผ่าน โดยไม่มีการหลุดหรือสลับ transport ซ้ำ ๆ (flapping)
- [ ] การเปลี่ยน WSS → P2P และ P2P → WSS → P2P ต้องไม่ทำให้ session reset, stream ค้าง, packet ซ้ำ หรือข้อมูลหายที่สังเกตได้
- [ ] เวลา P2P establishment ต้องวัดและรายงาน p50/p95; ห้ามอ้างว่าเร็ว/เสถียรจาก HELLO_ACK หรือ ICE Connected เพียงอย่างเดียว

หากสภาพเครือข่ายไม่อนุญาต Direct P2P ให้คง WSS fallback และรายงานว่า P2P ไม่สามารถผ่าน NAT/Firewall ใน topology นั้น ไม่ถือว่า fallback เป็นหลักฐานว่า P2P ผ่านแล้ว

### 8.3 แนวทางแก้จากหลักฐานล่าสุดใน result.md

สถานะล่าสุดจาก `result.md`: Engine เรียนรู้ endpoint และได้รับ HELLO_ACK หลัง probe sweep fix แต่ยังไม่มีหลักฐาน PING/DATA ต่อเนื่อง จึงยังไม่ถือว่า Direct UDP stable; inbound UDP ไปยัง Engine ที่ไม่มี outbound flow มาก่อนดูเหมือนถูก provider NAT/firewall กรอง และ public mapped port จาก STUN ไม่ตรงกับ local bind port ในบางรอบ ทั้งหมดนี้เป็นข้อสังเกต/สมมติฐานที่ต้องพิสูจน์เพิ่ม ไม่ใช่ root cause ที่ยืนยันเด็ดขาด

- [ ] **หยุดการเพิ่มอัตรา port spray**; อัตราประมาณ 12,800 datagrams/s และ budget ที่ reset เมื่อ candidate base เปลี่ยนยังไม่ใช่ hard cap และยังไม่มีหลักฐานว่าแก้ปัญหาได้อย่างเสถียร
- [ ] ออกแบบใหม่ให้ probe มี global per-session hard budget, global time limit, destination allowlist, rate limit, backoff และ cancellation ซึ่ง reset ตาม candidate ไม่ได้
- [ ] ตรวจสอบว่า provider เปิด inbound UDP ได้จริงหรือไม่ และตรวจ mapping ด้วย packet capture/log ทั้งสองด้าน; แยก provider firewall, endpoint-dependent mapping, phone CGNAT และ app socket behavior ออกจากกัน
- [ ] เปรียบเทียบทางเลือก Direct UDP กับ WebRTC DataChannel แบบ STUN-only บน topology เดียวกัน แล้วเลือก primary Direct transport จากผล benchmark จริง ไม่เลือกจากความรู้สึกหรือชื่อเทคโนโลยี
- [ ] ห้ามคง UDP และ WebRTC เป็นเส้นทางหลักซ้อนกันโดยไม่มี transport policy เดียวและเหตุผลจาก benchmark; ลดความซับซ้อนหาก transport หนึ่งพิสูจน์ว่าเสถียร/เร็วกว่า
- [ ] ตรวจว่า HELLO → HELLO_ACK → bidirectional PING → DATA → ACK ทำงานต่อเนื่องทั้งสองทิศทาง; HELLO_ACK หรือ ICE Connected อย่างเดียวไม่ใช่ proof
- [ ] เพิ่ม health check ที่ตรวจ application data จริงและกำหนด failover threshold จาก RTT/loss/timeout; ป้องกันการสลับไปมาจาก transient packet loss
- [ ] ทดสอบ head-of-line blocking, queue growth, backpressure, congestion control และ fairness ระหว่าง rpc/term/screen/files
- [ ] ตรวจ MTU/fragmentation/reassembly และ packet loss; หลีกเลี่ยง custom fragmentation ที่ไม่มี retransmission หรือ congestion control หากทำให้ screen/files กระตุก
- [ ] เพิ่ม IPv6 Direct candidate support เพื่อเป็นเส้นทางตรงเมื่อทั้งสองฝั่งมี global IPv6 แต่ต้องทดสอบ route/firewall จริง
- [ ] เมื่อ Direct P2P ไม่สามารถทำได้ ให้ fallback WSS อย่างรวดเร็วและคง session; ห้ามแก้ด้วย TURN/DERP/Peer Relay หรือ relay provider อื่น

### 8.4 Definition of Done ฉบับนี้

งานจะยังไม่ถือว่าเสร็จเพียงเพราะ build ผ่าน, ICE connected, endpoint learned หรือ HELLO_ACK ปรากฏ ต้องมีหลักฐานต่อไปนี้ครบ:

1. Direct P2P ส่ง application DATA และ ACK ได้สองทิศทางต่อเนื่อง พร้อมทุก channel ที่รองรับ
2. ผ่าน smoke, stability, concurrent-load และ failover/recovery ตามลำดับ; ทำ final soak 10 นาทีเพียงครั้งเดียวต่อ candidate/release หลังการทดสอบสั้นผ่านทั้งหมด โดยไม่มี transport flapping หรือ stream ค้าง (ไม่ต้องรัน soak ซ้ำทุก iteration)
3. ผ่าน benchmark เทียบ Tailscale Direct SSH ตามเกณฑ์ในข้อ 8.2 หรือมีผลวัดชัดเจนว่าข้อใดไม่ผ่านและเพราะอะไร
4. ทดสอบ failover/recovery โดยไม่มี session reset และไม่มี packet loss/duplication ที่เกิดจากการสลับ transport
5. มีหลักฐานจาก packet capture/config/runtime ว่าไม่มี TURN/TURNS/DERP/Peer Relay/data relay ถูกใช้
6. รายงานผลแยกตาม network topology; ไม่เหมารวมว่า P2P ใช้ได้กับ NAT ทุกชนิด
7. อัปเดต `result.md` ด้วย commit, build artifact, test logs, benchmark data และข้อจำกัดจริง

**ลำดับความสำคัญใหม่:** (1) พิสูจน์ Direct path แบบ bidirectional และต่อเนื่อง (2) แก้ transport reliability/congestion/failover (3) benchmark เทียบ Tailscale Direct (4) ทดสอบหลาย topology (5) ค่อยตัด Named Tunnel เมื่อ public WSS access path พร้อมและทดสอบแล้ว


---
สถานะเริ่มต้น: **ตรวจ source แล้ว / ยังไม่ได้เริ่มแก้ implementation**  
ให้ทำตาม phase ตามลำดับ และอัปเดต checkbox พร้อมผลทดสอบจริงเท่านั้น
