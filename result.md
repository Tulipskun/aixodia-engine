# AIxodia Direct P2P — ผลลัพธ์และข้อจำกัด

อัปเดตล่าสุด: 2026-12-12T15:55:52Z  
สถานะในเอกสารอ้างอิง commit: `27285ed` (docs: fix result.md line breaks and numbering)  
อ้างอิงแผน: `task.md` (commit `e36ccef`)  
Engine HEAD ที่ release แล้ว: `e43cff3` (release digest `acbeb9b4cbb16d1404fb6077c7f9143f53c6e9457c00be267f21e3be39c49a74`)  
App HEAD ที่ release แล้ว: `a44a78b` (`versionName 1.0.202612121539`)  
เครื่องทดสอบ: realme GT Neo 3T ผ่าน Tailscale SSH (`100.77.84.2:8022`) + adb `127.0.0.1:5555`  
Engine สำหรับทดสอบ: sg3 (instance `140def96-7e2d-404e-a8fc-9422aa8388c1`)

> เอกสารนี้บันทึกเฉพาะสิ่งที่ตรวจจากโค้ด/log จริง ข้อที่ยังไม่พิสูจน์จะระบุชัดว่า "ยังไม่ยืนยัน"

## 1. สิ่งที่แก้และสถานะ

### 1.1 ก่อนหน้า v2 (พื้นฐานที่ใช้งานได้บางส่วน)

- WebRTC answering side บังคับ DTLS role เป็น Server — แก้ simultaneous-open SCTP deadlock หลัง ICE Connected
- เคลียร์ deferred `setLocalDescription` ใน `room.html` กลับเป็น immediate — เป็นสาเหตุหลักที่ candidate flow พัง
- Suspend-while-alive สำหรับ attempt ที่เคย prove แล้ว / never-proved ให้ dial out และ redial
- Bridge self-heal, zombie winner reap, `Throwable` guard, `groupActive` gate
- Dial deadline นับจากเวลา ICE-connected ไม่ใช่เวลาเริ่ม dial ทั้งสองฝั่ง
- UDP direct transport รุ่นแรก (v1): engine bind พอร์ตคงที่ 40241, STUN หา public endpoint, phone ส่ง HELLO, engine เรียน endpoint จาก source ของ datagram ที่ถอด AEAD ผ่าน, proved window 15s หลังแก้จาก 6s, ping ทุก 2s, loop ห่อไม่ให้ตายเงียบ
- พิสูจน์ end-to-end ด้วย v1 แล้ว: test device prove ที่ 13:49:32Z, main phone learn ที่ 15:16:35Z จาก `1.0.211.91:35318` มี PING ต่อเนื่องที่ 15:16:36 และ 15:16:41

### 1.2 UDP protocol v2 (ตาม task.md P0/P1 บางส่วน) — `76f2759` (engine) + `a44a78b` (app)

- ทุก datagram มี header: magic, type, sender counter (สุ่ม seed ใต้ 2^62 ฝั่ง phone / random seed ฝั่ง engine), fragment id/index/count
- Replay window แบบ sliding 64 counters ทั้งสองฝั่ง: counter ใหม่สุดชนะ, counter เก่าในหน้าต่างที่ยังไม่เห็นรับได้, replay/duplicate ตก
- Fragmentation ที่ 1200 bytes + reassembly หมดอายุใน 5 วิ แทน datagram เดี่ยวขนาด 16KiB
- จำกัดขนาด datagram ฝั่ง engine ที่ 2048 bytes (`MAX_DATAGRAM`)
- Spray มี budget ต่อ episode: `PROBE_BUDGET = 60000`, `PROBE_EPISODE = 30s`
- STUN ล้มเหลว: fallback ไป egress address จาก throwaway socket และไม่ publish ที่อยู่ unspecified (`0.0.0.0`) อีกต่อไป ถ้าหา public endpoint ไม่ได้เลยจะ disable direct

### 1.3 Probe sweep fix — `e43cff3` (engine, release แล้ว, กำลัง/เพิ่ง deploy sg3)

- สาเหตุที่ sweep ไม่เคยไปถึงพอร์ตไกล: เดิมทุกครั้งที่ ICE candidate base เปลี่ยน (ทุก dial ~20 วิ และทุก candidate trickle) จะ reset `index = 0` กลับ offset 0 ทำให้ช่วงไกลไม่เคยถูก spray เลย
- Fix: ไม่ reset `index` ข้าม base (budget/episode ยัง reset ตาม base เดิม), เพิ่มอัตราเป็น 64 datagram ทุก 5ms (~12800/s ภายใต้ budget)
- CI ผ่าน, release digest `acbeb9b4...a74`, binary บน sg3 ถูกแทนที่และ `aixodia status` ตอบได้หลัง restart (15:53Z)
- หลัง deploy รอบนี้ evidence แรกมาแล้ว: `peer endpoint learned src=1.0.211.91:44080` และ `datagram received kind=2` (HELLO_ACK ตอบ spray) ที่ 15:53:42Z — ยืนยันกลไก spray-hit แล้วตอบกลับได้จริง แต่ในรอบเฝ้า ~40 วิถัดมายังไม่เห็น PING (kind=4) หรือ DATA (kind=3) ต่อเนื่อง จึงยังไม่ถือว่า proved เสถียร

## 2. หลักฐานที่ตรวจแล้ว

| ประเด็น | ผลตรวจ |
|---|---|
| Unit test engine v2 (`cargo test -p aixodia-relay` บนเครื่อง build) | ผ่าน 8 tests (รวม replay window และ reassembler ใหม่) |
| Clippy engine (`-D warnings`) | ผ่าน ไม่มี warning |
| Unit test app (`RoomClientTest`) | `BUILD SUCCESSFUL` |
| CI หลังแก้ format | `completed/success` |
| Engine recv loop ยังทำงาน | ส่ง datagram ดิบไป `127.0.0.1:40241` แล้วเห็น `undecryptable datagram dropped src=127.0.0.1:35045` ที่ 15:50:41Z |
| Public IP ของ sg3 | `172.241.7.165` ตรงกับ endpoint ที่ publish และ socket bind `0.0.0.0:40241` จริง (`ss -lunp`) |
| ICE จาก test phone | Connected เกิดหลายครั้ง, สัญญาณ candidate `1.0.211.91:... related 192.168.0.105:...` มาถึง engine ปกติ |

## 3. ทดสอบเส้นทาง UDP และข้อสรุปเชิงกลไก (สำคัญ)

ทดสอบที่ 15:50–15:51Z หลัง deploy v2 ไป sg3:

1. App บน test device ส่ง HELLO ทุก 1 วิไปที่ `172.241.7.165:40241` แต่ engine ไม่เห็น datagram เลย (`peer endpoint learned = 0`, `datagram received = 0`, `undecryptable = 0` ตั้งแต่ 15:47Z) ทั้งที่ logcat ไม่มี `udp send failed`
2. ส่ง UDP ดิบจาก Termux บน test device ไป sg3 พอร์ต 40242/40241/19302 — ไม่มาถึง listener/engine เลย
3. ส่ง UDP ดิบจากเครื่อง build (Altare Go, คนละ public IP) ไป sg3 พอร์ต 40242/40241 — ไม่มาถึงเช่นกัน
4. ส่งจาก sg3 ไป public IP ของตัวเอง — ไม่เห็นใน engine log (hairpin กลับมาไม่ได้)
5. Loopback `127.0.0.1:40241` มาถึง engine ปกติ (ข้อ 2 ในตาราง)

ข้อสรุปเชิงกลไก: **inbound UDP ที่ยังไม่มี flow ออกไปก่อนถูก NAT/firewall ของ provider ฝั่ง sg3 ทิ้ง** (stateful mapping ต่อ destination) แม้ socket จะ bind อยู่และ public IP จะถูก STUN ถูกต้อง flow ที่ engine เป็นฝ่ายเริ่มออกไปก่อน (เช่น ICE/STUN ของ rtc และ spray HELLO) จะเปิดทางให้ขากลับผ่านได้

ผลต่อเนื่อง:

- Phone HELLO ฝ่ายเดียวไม่พอ ต้องรอให้ spray ของ engine ไปโดน mapped port จริงของ DatagramSocket ฝั่ง phone ก่อน phone จะตอบ HELLO_ACK/PING กลับมาตาม flow นั้น engine จึง learn ได้
- นี่อธิบายทั้งอาการ v1 (learn ได้เป็นครั้งคราวตอน spray โดนพอร์ต) และอาการหลัง 15:16:41 ที่ main phone หยุดส่งต่อ
- อธิบายด้วยว่าทำไม test matrix ข้างบนไม่ผ่านแม้แต่จากเครื่อง build: ไม่ใช่บั๊กของ app อย่างเดียว

## 4. อาการที่รายงานและสถานะปัจจุบัน

- `rpc` ค้างเป็น WSS ทั้งที่ term/screen/files เป็น P2P: **ยังไม่ยืนยันว่าหาย** ต้องรอผล learn รอบหลัง deploy `e43cff3`
- Latency แย่กว่า SSH ใน Termux ผ่าน Tailscale (baseline direct ~36ms): **ยังไม่วัดซ้ำหลัง v2**
- Main phone UDP หยุดหลัง 15:16:41Z: สอดคล้องกับกลไกในข้อ 3 แต่ยืนยันสาเหตุสุดท้ายบนเครื่องนั้นไม่ได้เพราะเข้าถึงระยะไกลไม่ได้

## 5. ข้อจำกัดและสิ่งที่ยังไม่ยืนยัน (ทั้งหมดที่เจอ)

### 5.1 ยังไม่ยืนยัน / ค้างอยู่

1. **fix `e43cff3` ทำให้ learn เกิดแล้ว 2 ครั้ง (15:53:42Z และ 15:55:49Z คนละพอร์ตต้นทาง) แต่ยังไม่ proved ต่อเนื่อง** — ยังไม่เห็น PING (kind=4) หรือ DATA (kind=3) ต่อหลัง HELLO_ACK ต้องเฝ้า log รอบยาวและเช็ค Transport ในแอปว่าหลุดกลับ WSS หรือไม่2. **public port ที่ STUN คืนมาไม่คงที่** — หลัง restart 15:53 engine publish `172.241.7.165:64342` ทั้งที่ bind โลคัล 40241 ขัดกับสมมติฐาน port-preserving เดิม ชี้ว่า mapping ของ provider เป็น endpoint-dependent/phone-initiated ไปยังพอร์ตที่ publish อาจถูกทิ้งได้แม้ spray reply จะผ่าน3. **hard bound ของเวลาไป P2P ยังไม่มี** ต่อ dial เป็นอิสระต่อกัน การโดนพอร์ตเป็นความน่าจะเป็นภายใต้ NAT ปัจจุบัน4. **sg6 ยังไม่ deploy v2 + probe fix** ตามวินัย verify sg3 ก่อน ค่อย deploy sg65. **main phone ตรวจระยะไกลไม่ได้** ไม่ทราบ `versionName` ที่แสดงจริงบนเครื่องนั้น อย่า overwrite งานนี้ด้วยการเดาว่าอัปเดต/ไม่อัปเดต6. **ยังไม่มี packet capture ยืนยันว่าไม่มี TURN/DERP traffic** (Phase 6 acceptance ของ task.md ยังไม่เสร็จ)7. **ยังไม่ได้ทดสอบจริงทุกเครือข่าย** (cellular หลายค่าย, WiFi หลาย router, NAT rebinding/handover, restart WiFi/app)
### 5.2 ข้อจำกัดเชิงออกแบบที่ยอมรับ/ยังอยู่

7. **Spray budget ยังถูก reset ทุกครั้งที่ base เปลี่ยน** (`episode_sent = 0`, `episode_start = now`) ดังนั้นในทางปฏิบัติ spray วิ่งต่อเนื่องตราบที่ยังไม่ proved และยังมี candidate เข้ามา budget จึงยังไม่เป็น hard cap จริงตามเจตนา task.md P0 ต้องออกแบบ episode ใหม่ถ้าต้องการเพดานแข็ง
8. **อัตราสูง ~12800 datagram/s ระหว่าง spray** อาจสร้างภาระ CPU/แบนด์วิดท์และดูผิดปกติต่อ provider ควรมี rate ต่อ destination ที่ทดสอบได้
9. **Replay window reset เมื่อ source address เปลี่ยน** ตามการออกแบบ roaming/reconnect ดังนั้น replay ข้าม address change ยังกันไม่ได้เต็มที่
10. Windows ของ replay แคบ (64 counters) flow ที่ reorder ไกลกว่านั้นจะถูกทิ้ง
11. **Fragmentation ไม่มี retransmission** fragment หาย 1 ชิ้น = packet ทั้งก้อนหาย ต้องพึ่งชั้นบน/replay ของ room เอง
12. **IPv6 ไม่รองรับ**: bind `0.0.0.0`, parse srflx แบบ IPv4 เท่านั้น, STUN parser เป็น IPv4
13. **STUN fallback แบบ egress IP อาจไม่ใช่ public endpoint จริง** (ใช้ร่วมกับ UDP_PORT คงที่) direct อาจใช้ไม่ได้ในเคสนี้และ WSS ต้องรับช่วงต่อ
14. **หลายเครื่องพร้อมกันไม่ได้**: ตั้งใจเครื่องเดียว มี kick session เก่าพร้อม grace 30 วิ (newcomer ถูกปฏิเสธถ้า session เดิมอายุไม่ถึง 30 วิ)
15. **NAT ของ phone เป็นตัวแปรหลัก**: CGNAT (เช่น `1.0.211.91`) กระโดดพอร์ตหลักพันภายในไม่กี่วิ, inbound filtering แบบ endpoint-restricted ต้องให้ engine ส่งก่อนเสมอ
16. **Provider NAT ฝั่ง engine อยู่เหนือการควบคุม**: ถ้า mapping ไม่ตรงตามที่คาด direct จะไม่เกิดและระบบต้องพึ่ง spray + WSS fallback เท่านั้น
17. **เห็น debug ผ่าน log-filter เท่านั้น**: ต้องมี `aixodia_relay=debug` ในไฟล์ log-filter (sg3 ใช้ `info,aixodia_relay=debug`) ไม่งั้นไม่มีหลักฐาน `datagram received`/`undecryptable`
18. **ไม่มี telemetry ที่เก็บ heartbeat ลง D1/KV** ตามที่ task.md ระบุ (P1)
19. **Transport state machine ไม่ตรงเป๊ะทั้งสองฝั่ง** มี state กระจายตาม transport (UDP proved วัดจาก `last_rx`, RTC วัดจาก ICE/probe) ยังไม่ได้รวมเป็น state machine เดียว
20. **Named Tunnel / Cloudflare dependency ยังอยู่** (Phase 5 ของ task.md ยังไม่ทำ) ต้องมีเส้นทาง WSS จากภายนอกก่อนตัดออก
21. **App บน test device ถูก force-stop ไว้บางช่วง** เพื่อให้ main phone เป็นเจ้าของ session การเปิดเครื่องทดสอบจะ kick main phone ตามกติกา
22. **ดิสก์โฮสต์ต่ำมาก** (sg3 เหลือ ~32GB จาก 876GB, ใช้ ~96%) ห้ามโหลด/build หนักบนเครื่องนี้และต้องลบไฟล์ชั่วคราวหลังสลับ binary

## 6. ขั้นต่อไปที่ต้องทำเพื่อปิดงาน

1. เฝ้า sg3 log หลัง `e43cff3`: ต้องเห็น `peer endpoint learned` และ `datagram received kind=4` ต่อเนื่อง, เช็ค Transport ในแอปว่าทุก channel เป็น P2P
2. วัด latency เทียบ Termux SSH ผ่าน Tailscale direct (~36ms) ในเงื่อนไขเดียวกัน
3. ถ้า learn ยังไม่เกิด: พิจารณาเปลี่ยน spike ให้ phone ทำ punch โดยส่ง burst หลายพอร์ตไป engine พร้อมกัน หรือให้ engine spray ถูก directing ด้วยข้อมูลพอร์ตจริงจาก phone ผ่าน WSS (ต้องออกแบบใหม่ ไม่ใช่เดา)
4. ออกแบบ spray episode ใหม่ให้ budget เป็น hard cap จริงและทดสอบอัตรากับ provider
5. Packet capture ยืนยันไม่มี TURN/DERP, ทดลองหลายเครือข่าย, จึง deploy sg6
6. ทำ Phase 5/6 ของ task.md: ตัด Named Tunnel เมื่อพร้อม และ acceptance tests

## 7. Commit อ้างอิง

- `138c632` relay: widen udp proved window to match the phone ping cadence
- `fdf578d` room: widen udp proved window, ping faster, never let the udp loop die silently
- `76f2759` relay: udp protocol v2 — counters, replay window, fragmentation, bounded spray
- `a44a78b` room: udp protocol v2 — counters, replay window, fragmentation
- `7c408f2` relay: format udp v2 tests
- `e43cff3` relay: keep udp probe sweep index across candidate bases
- `8011a14` room: accept udp from the engine address on any port
- `c2c4741` room: direct UDP transport (magicsock-lite) ahead of WebRTC
