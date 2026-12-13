# AIxodia Direct P2P — ผลลัพธ์และข้อจำกัด

อัปเดตล่าสุด: 2026-12-12T18:54Z  
สถานะในเอกสารอ้างอิง commit: engine `a926be6`, app `ebb3960` (`versionName 1.0.202612121709`)  
ขอบเขตที่ตัดออก: **IPv6 ไม่ทำ** ตามคำสั่งผู้ใช้ 2026-12-12 — ไม่เช็คและไม่ implement IPv6 direct ในงานนี้ (รายการ IPv6 ใน task.md ให้ข้าม)  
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
- หลัง deploy รอบนี้ evidence มาแล้ว: `peer endpoint learned` 6 ครั้ง (15:53:42Z เป็นต้นไป คนละพอร์ตต้นทาง) และนับ datagram ตั้งแต่ 15:53Z ได้ kind=2 ×6, kind=1 ×2, kind=4 (PING) ×31, kind=3 (DATA) ×14 โดย burst หลักอยู่ช่วง 16:00:07–16:04:46Z — ยืนยันว่าสองทิศทางส่งได้จริงเป็นช่วง ๆ แต่ยัง flap และยังไม่ถือว่า proved เสถียร (ข้อความเดิมที่ว่า "ยังไม่เห็น PING/DATA" เป็นจริงเฉพาะตอน 15:54Z และ stale แล้ว)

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

### 3.1 Phase A diagnostics (2026-12-12T16:13Z–16:23Z, ไม่แก้โค้ด)

- **IPv6:** sg3 มีแค่ ULA `fdba:17c8:6c94::17/64` ผ่าน NAT64 gateway ไม่มี global IPv6 (`curl -6` ไม่ผ่าน) และ wlan0 ของ test device ก็ไม่มี GUA (มีแค่ Tailscale `fd7a:...`) หมายความว่าเส้นทาง IPv6 ตรง ๆ ใช้ไม่ได้ใน topology ทดสอบนี้ ส่วน cellular ของ main phone ยังไม่ยืนยัน — **อัปเดต: ผู้ใช้สั่งตัด IPv6 ออกจากขอบเขตแล้ว ไม่ทำต่อ**
- **STUN mapping:** ยิง STUN จาก socket เดียวไป 3 servers ได้ mapped port ตรงกับ local port ทุกครั้ง (endpoint-independent, port-preserving เมื่อพอร์ตว่าง) แต่พอร์ตที่ engine publish ข้าม restart ไม่คงที่ (40241, 16167, 64342 ทั้งที่ bind 40241) สอดคล้องกับ shared pool ของ provider ที่แทนพอร์ตเมื่อชนกับผู้เช่ารายอื่น — เป็นข้อสันนิษฐานที่สอดคล้องข้อมูล ไม่ใช่ข้อสรุปเด็ดขาด
- **แก้ข้อสันนิษฐานในรีวิว:** STUN ใช้ socket เดียวกับ data socket (`discover_public(&socket)` ใน `udp.rs`) ไม่ใช่คนละ socket ดังนั้นพอร์ตไม่ตรงมาจาก NAT ของ provider ไม่ใช่บั๊ก socket ฝั่ง engine
- **Session churn ทุก ~30–60 วิ:** log `attach` สลับขนาดจอ `54x43` / `49x16` สลับกันและ `udp_endpoint` ถูกประกาศใหม่ทุกนาที ขณะที่ทั้ง test device และ main phone เปิดแอปค้างไว้ — ตรงกับพฤติกรรม kick/grace 30 วิของ engine (`lib.rs`): สองแอปเตะกันไปมา แต่ละ session ใหม่เรียก `clear_peer()` ทำให้ proved UDP หลุดทุกครั้ง
- **หลัง force-stop แอปบน test device (16:18:38Z):** session นิ่งทันที (0 `room closed` ใน 4 นาที, offers ยังมาทุก ~20 วิ) แต่ main phone ไม่ส่ง UDP datagram เลยใน 4+ นาทีทั้งที่ spray ทำงาน (restart sweep ต่อเนื่อง) — สอดคล้องกับสมมติฐานว่า CGNAT ฝั่ง cellular เป็น endpoint-restricted (ยอมรับเฉพาะพอร์ตต้นทางที่ publish ไว้) ต่างจาก WiFi router ของ test device ที่เป็น address-restricted แล้วยังไม่ยืนยัน ต้องใช้ capture ยืนยัน
- **tcpdump:** sg3 ไม่มี binary และยังไม่ได้ติดตั้ง (ต้องอนุมัติ package ก่อน); ฝั่ง test phone มี `/system/bin/tcpdump` พร้อมใช้; metadata endpoint ของ provider ไม่ตอบจากในเครื่อง (host คือ NAT 172.18.0.24) จึงเช็ค security group จากในเครื่องไม่ได้ ต้องดูจาก console ของ provider
- **capture/tcpdump ฝั่ง phone (16:30–16:32Z):** ใช้ `/system/bin/tcpdump` ผ่าน KernelSU ได้ (sg3 capture ตรงไม่ได้: ไม่มี tcpdump และ AF_PACKET ถูกปฏิเสธ) ในหน้าต่าง ~90 วิเห็น app HELLO ออก 32 แพ็กเก็ตไป `172.241.7.165:64342` จาก local port 40029 แต่ **ไม่มี spray packet มาถึง socket นั้นเลย** ทั้งที่ engine log ยืนยันว่า spray ทำงานอยู่
- **NAT ฝั่ง phone (WiFi):** STUN ซ้ำ 6 รอบจาก socket เดียวได้ mapped port = local port (40123) คงที่ทุกแพ็กเก็ตและทุกปลายทาง — เป็น port-preserving, endpoint-independent mapping อย่างน้อยในเส้นทาง WiFi นี้
- **filter test:** ส่งจาก sg3 ทั้งจาก ephemeral port และ bind พอร์ต 64342 ตรง ๆ ไปยัง phone socket ที่เพิ่ง outbound ไป engine endpoint ก่อน — ไม่มีแพ็กเก็ตไหนมาถึง phone เลย (public src port จริงหลัง NAT ของ sg3 ไม่รู้ จึงแยก filtering ของ phone ไม่ขาด); ตัวควบคุมด้วยเครื่อง build (Altare Go) ก็ถูก inbound filtering ของฝั่งนั้นทิ้งเช่นกัน สรุปได้เพียงว่า unsolicited inbound UDP ผ่านไม่ได้ทั้งคู่ ห้ามสรุปชนิด filtering ของ CGNAT จากชุดนี้
- **สรุป Phase A:** ปัญหาหลักแยกเป็น 3 ชั้นที่ต้องไม่ปนกัน — (ก) session churn จากสองแอปเปิดพร้อมกัน (แก้เชิงปฏิบัติการได้แล้ว), (ข) provider NAT/firewall ฝั่ง sg3 ที่ทิ้ง inbound ไม่ primed, (ค) CGNAT ฝั่ง phone ที่ต่างชนิดกันตามเครือข่าย Phase B (birthday spray หรือ simultaneous-open แบบ ICE) ต้องออกแบบหลังแยก (ข)/(ค) ด้วย capture ก่อน
- **Phase B ขั้นแรก (แก้ฝั่ง phone):** ให้ phone ตอบ HELLO_ACK และส่งต่อยัง endpoint ต้นทางจริงของแพ็กเก็ตที่ได้รับ (packet source) แทนพอร์ตที่ publish จาก STUN — เพราะ flow ที่ spray เปิดจริงที่ provider NAT อาจใช้ public port คนละตัวกับ STUN mapping การตอบไปยัง published endpoint จึงอาจถูกทิ้งทั้งที่ spray ไปถึง phone แล้ว วิธีนี้เลียนแบบ endpoint learning แบบ ICE และไม่ต้องเปลี่ยน wire protocol — **ลงมือแล้ว: app `88849da`** (build ผ่าน, ติดตั้งบน test device เป็น `1.0.202612121638`/`...1653` แล้ว)
- **ต้นเหตุ session churn ยืนยันแล้ว (ไม่ใช่ timer ลึกลับ):** เพิ่ม log เหตุผลใน `stop()` ของแอป (app `8d1ffb5`) แล้ว logcat โชว์ `Room socket failed EOFException` ทุก ~5 วินาทีจากฝั่งที่ถูกปฏิเสธช่วง grace และสำเร็จสลับกันทุก ~31 วินาที — คือ test device และ main phone แย่ง session กันตามกติกา kick/grace 30 วิของ engine เป๊ะ ๆ (`lib.rs`) แต่ละครั้งที่สลับคือ Connection ใหม่ + UDP socket ใหม่ + `clear_peer()` ฝั่ง engine การ force-stop แอปทดสอบทุกครั้งหลังทดสอบจึงจำเป็น และ wireless capture ที่เห็น socket ใหม่ทุก ~60 วิคือผลของวงจรนี้ ไม่ใช่พฤติกรรมปกติของเครื่องเดียว
- **capture รอบยาว 4 นาที:** app HOME ออกไป 64342 จาก 4 local ports ที่เปลี่ยนตาม session (37912, 46575, 39767, 47564) และไม่มี inbound UDP ไปยัง socket เหล่านั้นเลยในหน้าต่างนั้น ส่วน ICE ของ WebRTC มาถึง phone ปกติ (engine ยิงหา srflx endpoint ของ ICE sockets ที่แลกผ่าน signaling ทั้งสองทิศพร้อมกัน)

### 3.2 Phase B: priming ไปยัง endpoint ตรง ๆ (2026-12-12T17:05Z–18:19Z)

- **tcpdump บน sg3:** ติดตั้งตามที่ผู้ใช้อนุมัติแล้ว (`apt-get install tcpdump`) แต่ capture ไม่ได้อยู่ดีเพราะ container ไม่มี CAP_NET_RAW (`Operation not permitted`) — เหลือ capture ฝั่ง phone เป็นหลักฐานฝั่งขาเข้า **ภายหลังลบออกแล้วตามคำสั่งผู้ใช้ (2026-12-12, `apt-get remove tcpdump` + autoremove libpcap) เพราะใช้งานไม่ได้**
- **ทดสอบแยกชั้นด้วย socket ทดลองบน sg3:** socket ที่ STUN ได้ mapped port = local port (preserved) ยิงไปยัง phone ที่ส่ง outbound ค้างไว้ถึง phone ได้ src port ตรงเป๊ะ; แต่ถ้า socket นั้น spray ไปหลายพัน destination ports ก่อน หรือ idle 180 วิ แพ็กเก็ตชุดเดียวกันไปไม่ถึงเลย — สรุปว่า (ก) spray ทำให้ socket ถูก provider ตัดทิ้งชั่วคราว (พฤติกรรมเหมือน port-scan blackhole) และ (ข) mapping หมดอายุเมื่อ idle หลายนาที
- **แก้ engine:** bind ephemeral จน STUN mapping ตรง local port (`b6d6ce6`), รับ `udp_peer` ที่ phone รายงาน mapped endpoint ของ socket ตัวเองแล้วยิง priming ตรง ๆ ทุก 200ms + retry ทุก 2 วิจน proved/หมด session (`cbb365f`/`a926be6`), **ลบ spray ทั้งระบบ** (`3803841`, −168 บรรทัด) และส่ง STUN keepalive ทุก 5 วิจาก direct socket เพื่อรักษา mapping (`1ff2426`)
- **แก้ app:** STUN จาก data socket ตัวเองตอนเริ่ม loop แล้วรายงาน `udp_peer` ผ่าน `/room` (`ebb3960`) พร้อม endpoint-learning จาก packet source ที่ทำไว้ก่อนหน้า (`88849da`)
- **ผลที่วัดได้:** หน้าต่างที่ allocation ตรงกัน proved ทันที (<1 วิหลังรายงาน) เช่น 17:50:52Z และ 17:55:04Z มี PING ต่อเนื่องทุก 2 วิเต็มหน้าต่าง 31 วิ; วันที่ 18:18:17–18:18:28Z มี DATA (kind=3) จาก phone ผ่าน direct UDP 10 แพ็กเก็ตระหว่างพิมพ์คำสั่งทดสอบใน terminal; หลายหน้าต่างยังไม่ land เพราะ allocation ของ provider สำหรับ destination tuple นั้น variances ตามเวลา แต่ priming retry ต่อเนื่องทำให้หน้าต่างถัดไปมีโอกาสใหม่โดยไม่ต้องแตะ phone
- **sg6:** deploy ผ่าน SSH `root@nl-ams01.altare.global -p 25065` เสร็จและยืนยันแล้ว (2026-12-12T18:31Z): self-update สลับ binary เป็น release ล่าสุดแล้ว (digest `8b22349c...`) แต่ process ไม่ได้รันต่อหลังสลับ จึง start engine ใหม่ทาง SSH — gateway ใหม่ `https://sail-dynamic-objects-pets.trycloudflare.com`, publish ลง rendezvous แล้ว และ `POST /api/update` ตอบ `update:false` (published `2026-12-12T18:24:48Z`) ยืนยันว่าอยู่ build ล่าสุดจริง

### 3.4 เจาะ UDP ให้เร็วแบบ Tailscale โดยไม่ใช้ VPN (2026-12-13)

- วัดจริง: `ss -lunp` ชี้ engine ที่พอร์ตที่ publish (`.`54596`) แต่ log ไม่มี `datagram received` เลยในหน้าต่างสด การทดลองแยกฝั่งยืนยันว่า socket ที่ publish รับ STUN response ได้ปกติ แต่ prime ออกไปไม่ถึง phone เพราะ NAT ของ provider ให้พอร์ต public ต่างกันต่อ destination flow — srflx ที่ phone รายงานจึงไม่ตรงกับ flow ที่ไปengine
- แก้แบบ Tailscale-lite (ไม่ใช้ VPN): engine prime ไปยัง endpoint ที่รายงานและพอร์ตข้างเคียง ±32 (ใกล้ก่อน, จำกัดจำนวน เพราะสเปรย์หลายพันพอร์ตเคยทำให้ provider blackhole) (`670a46c`, rustfmt `9dc6ec4`); phone รีเฟรช STUN srflx แล้วส่ง `udp_peer` ซ้ำทุก 5 วิจนกว่า path จะ proved (`9619a11`, app `1.0.202612130046`)
- Deploy engine digest `9613a690...` ขึ้น sg3 และ sg6 แล้ว (sg3 publish `public=172.241.7.165:42623`)
- การยืนยันบนเครื่องทดสอบจริง (channels กลายเป็น P2P ในไม่กี่วินาที) **ยังไม่ได้ทำ**: test device ออฟไลน์จาก Tailscale (`last seen 28m ago`) ระหว่างติดตั้ง build ใหม่

### 3.3 Files ใช้ WSS ตลอด (ข้อกำหนดใหม่ 2026-12-12T18:xxZ)

- ผู้ใช้กำหนดว่าไฟล์ไม่ต้องใช้ความหน่วงต่ำ ใช้ WSS ตลอดได้: engine ไม่รับ offer ของ files และส่ง packets ของ files ผ่าน WebSocket เสมอ (`25a0818`); app ไม่ launch direct attempt ให้ files, ไม่นับ files ใน publishDirect และส่ง files ผ่าน WebSocket เสมอ (`2b92cf3`, มี regression test `filesAlwaysUseTheWebSocketEvenWhenDirectIsProved`)
- Deploy แล้วทั้ง sg3 และ sg6 (SSH, digest `3f740162...`), ติดตั้ง app `1.0.202612121847` บน test device และยืนยัน Files panel ใช้งานได้จริง (รายการไฟล์จาก engine แสดงปกติ)
- ผลคือ bulk transfer ไม่แย่ง direct path ของ rpc/term/screen อีก และเกณฑ์เสร็จสิ้นของงานนี้ไม่รวม files บน direct path แล้ว

### 3.5 rpc เจาะไม่ได้ + เจาะช้า: root cause ที่พบในโค้ดและแก้แล้ว (2026-12-13, ยังไม่ deploy)

อ่านโค้ดครบทั้ง `link.rs`/`rtc.rs`/`lib.rs` และ `RoomClient.kt`/`room.html` แล้วพบสาเหตุเชิงกลไก 3 ข้อที่อธิบายทั้งสองอาการ — ทั้งหมดคือฝั่ง**โค้ดของเราเอง** ไม่ใช่ NAT ของ provider:

1. **engine ฆ่า attempt เองเมื่อ candidate queue เต็ม** (`link.rs`): `Control::Ice` ทำ `try_send` ลง channel ความจุ 64 แล้วถ้าเต็ม *และ attempt ยังไม่เคย proved* จะ `remove_attempt` ทันที แต่แอปสเปรย์ ±512 ต่อ srflx หนึ่งตัว = ส่ง `ice` control ได้ถึง ~1024 ตัวต่อหนึ่ง sub → คิวเต็มเกือบจะทันทีที่เริ่มสเปรย์ → **ทุก dial ที่สเปรย์ถูกฆ่าเองกลาง handshake** เหลือรอดเฉพาะ group 1 ที่ไม่สเปรย์ (exact pair) เท่านั้น; channel ที่ exact pair ไม่โดน (rpc ซึ่ง link ยุ่งที่สุดเพราะพา HTTP ทั้งหมด) จึงไม่มีทางกลับมาได้ → ตรงกับอาการ "rpc ค้าง WSS ขณะที่ตัวอื่น P2P"
2. **spray ซ้อน spray (candidate explosion)** (`rtc.rs`): `predicted_candidates` ขยายทุก candidate ที่ `typ srflx` — รวมถึง **guess ที่แอปส่งมา** (ซึ่ง foundation เป็น `1p<port>` และยัง `typ srflx`) → 240 guess ต่อ 1 guess ของอีกฝั่ง = หลักแสน candidate, ICE agent/CPU หมดไปกับการ add → DTLS/SCTP ไม่มีโอกาสเสร็จ
3. **คิว event ของ channel หนึ่งเต็ม = room session ตายทั้งเส้น** (`lib.rs`): `channels[ch].try_send(event)?` คืน Err → read loop จบ → session ถูกยกเลิก = ทุก channel เริ่ม dial ใหม่จากศูนย์; rpc คือ channel ที่ทำให้เกิดบ่อยที่สุด

แก้ที่ engine:

| ไฟล์ | เปลี่ยน |
|---|---|
| `link.rs` | candidate queue เต็ม = ทิ้ง candidate ตัวนั้น (log `candidate queue busy`) ไม่ฆ่า attempt อีก |
| `rtc.rs` | เพิ่ม `is_guess()`: guess (foundation `<base>p<port>`) ถูก add เข้า agent แต่ **ไม่ถูกขยายซ้ำ**; `SPRAY_LIMIT = 768` จำกัดคิว; candidate channel 64 → 512 |
| `lib.rs` | per-channel queue เต็ม: `Control::Ice` ทิ้งได้ (hint) นอกนั้นรอคิวแบบมี timeout 10s แทนการทำ session ตาย |

แก้ที่ app (repo `aixodia-app`, commit แยก):

| ไฟล์ | เปลี่ยน |
|---|---|
| `room.html` | สเปรย์ ±512 (1024 guess > เพดาน 256 remote candidate ของ ICE agent จึงถูกทิ้งและไปเบียด peer-reflexive slot) → **±120 = 240 guess** ตรงกับ band ของ engine |
| `RoomClient.kt` | `SUBS_PER_GROUP 1 → 2`: group 1 ประกอบด้วย sub 0 = exact pair และ sub 1 = สเปรย์ **stagger 2s ในกลุ่มเดียวกัน** (เดิมต้องรอ `DIAL_TIMEOUT` 15s ก่อนสเปรย์ครั้งแรก = ต้นเหตุ "เจาะช้า"); sub 1 ไม่ launch ถ้า sub 0 ICE connected แล้ว |
| `RoomClient.kt` | `CHANNEL_STAGGER_MS = 600`: rpc dial ก่อน, แล้ว term, แล้ว screen — engine 2 vCPU รับ 3 DTLS/SCTP พร้อมกันไม่ไหว และ rpc แพ้การแข่งทุกครั้ง |
| `RoomClient.kt` | สร้าง WebView bridge ตอน `start()` พร้อม WebSocket handshake แทนที่จะรอ tick แรกหลัง `hello` (ลด dead time หน้า dial ทุกครั้ง) |

### 3.6 หลักฐานจาก engine ที่รันอยู่จริง (sg-sgp03, 2026-12-13T09:4xZ)

วิเคราะห์ `~/.aixodia/engine.log` (03:00–09:35Z, 18 sessions, log-filter `info,aixodia_relay=debug`) แล้วได้ตัวเลขที่ยืนยันอาการ "rpc เจาะไม่ได้ ขณะที่ channel อื่นเป็น P2P":

| channel | group 1 (exact dial, attempt 8) | group ≥2 (sprayed) |
|---|---|---|
| **rpc** | **0 / 16 opened (0%)** | 20 / 194 opened (10%) |
| term | 16 / 16 opened (100%) | 29 / 143 (20%) |
| screen | 16 / 16 opened (100%) | 23 / 81 (28%) |

- ทุก session: term กับ screen เปิด data channel ที่ attempt 8 พร้อมกัน แต่ rpc **ไม่เคย**เปิดที่ attempt 8 เลย (0/16) — ไม่ใช่ความบังเอิญ
- timeline 03:43:50: ทั้ง 3 channel ส่ง offer attempt 8 ใน 8 ms, ได้ host+srflx ทั้งสองฝั่งครบภายใน 100 ms → term/screen ICE `Connected` ที่ 03:43:57.6 (**+7.4s = ICE retransmission ~5 รอบ**) ส่วน rpc ไม่ต่อและตายที่ deadline 15s พอดี (03:44:05) แล้ว redial เป็น attempt 16 (sprayed) ซึ่งต่อได้ใน **1.4s**
- แต่ละ attempt ไม่เคยมี candidate เกิน ~5 ตัว → **คิว candidate overflow (64) ไม่ใช่กลไกที่เกิดขึ้นจริง** ใน log นี้ (ต้องแก้สมมติฐานนี้ว่าไม่ใช่สาเหตุหลัก — แต่ยังคงแก้ไว้เพราะเป็นบั๊กจริงเมื่อสเปรย์กว้าง)
- กลไกจริงที่ตรงกับข้อมูล: exact pair ของ rpc ต้องใช้ ICE retransmit มากกว่า term/screen อยู่ ~1 รอบ (เกิน 15s) และสเปรย์รอบแรกเกิดขึ้นเฉพาะตอน group 2 (หลัง deadline) → rpc จึงต้องรอ 15s+ ทุกครั้ง
- ทั้งสองฝั่งสเปรย์พร้อมกันเฉพาะ group ≥2 แต่ band ของ sub ที่สเปรย์อยู่ผิด: `attempt % 8 = 1` ได้ band "+121..+360" ข้าม band ใกล้ที่สุด → แก้เป็น `spray_band()` ให้ sub 1 ใช้ band ใกล้ (±120) ก่อน

### 3.7 transport pool: เจาะ path เดียวใช้ร่วมทุก channel (2026-12-13)

อาการ "เจาะแยกทีละ channel" ทำให้ rpc (channel ที่ traffix หนักสุด) ต้องชนะ handshake ของตัวเอง ถ้าแพ้ก็ต้องอยู่บน WSS ทั้งที่ term/screen เป็น P2P ไปแล้ว และบน 2 vCPU การมี 3 DTLS/SCTP handshake พร้อมกันก็แย่ง CPU กันเอง

เปลี่ยนโครงสร้าง: **`crates/aixodia-relay/src/pool.rs` (new)** — attempts/winner/probe ย้ายจาก `Link` (ระดับ channel) ขึ้นเป็น pool ระดับ session
- `Pool::spawn` ถือ attempts ทุกตัว, `State::send` ส่งบน path ที่ proved ก่อน (active → spare), `State::elect` เลือก path, `pick()` คือ pure function ที่เทสต์แยกได้
- `Lib::serve` route `Offer`/`Ice`/`Down` ตรงเข้า pool ไม่ผ่านคิวของ channel (คิว 64 ต่อ channel เคยเต็มจน ICE ถูกทิ้ง)
- packet ที่มาจาก DC **route ตาม header ของ packet เอง** (`Packet::decode`) ไม่ใช่ตาม link ที่เปิด DC — นี่คือสิ่งที่ทำให้ path เดียวรับใช้ทุก channel ได้
- `Link` เหลือแค่ sequence state + journal; path ตาย → broadcast `Event::PathLost` → ทุก link replay journal ทาง WSS (peer ทิ้งซ้ำด้วย seq)
- **ไม่เปลี่ยน wire format เลย**: `Offer.ch` ยังเป็น label เดิม และ `State::send` prefer path ที่ label ตรงกับ channel นั้น → **แอปเก่ายังทำงานเหมือนเดิม** (แยก path ต่อ channel), แอปใหม่จะ dial แค่ 2 path แล้วใช้ร่วมกัน
- ตรวจ: `cargo test -p aixodia-relay` → **14 passed / 0 failed** (เพิ่ม `the_proved_path_keeps_carrying_traffic`, `a_dead_path_hands_over_to_the_spare_at_once`, `nothing_proved_means_nothing_to_send_on`, `the_first_proved_path_wins_when_none_is_active`), `cargo fmt` ผ่าน
- deploy จริงบน sg-sgp03: pid 113512, sha256 `36f816e2…` ตรงกับ build local, healthz ok

### 3.8 ฝั่งแอป: dial 2 path ไม่ใช่ 4 (2026-12-13)

`RoomClient.kt` เปลี่ยนจาก "dial ทุก channel" เป็น **2 transport slot**:
- `TRANSPORT_SLOTS = [RPC, TERM]` — slot 0 ใช้งาน, slot 1 เป็น spare ที่ proved แล้วค้างไว้ (probe ของ engine ทุก 2s ทำให้อบอุ่น)
- `transportFor(channel)`: ใช้ slot ของ channel เองถ้า proved (เข้ากับ engine ที่ prefer label ตรงกัน) ไม่งั้นใช้ slot ใดก็ได้ที่ proved
- `send()`: UDP direct → slot ที่ proved (path เดียวรับทุก channel เพราะ packet มี channel ใน header) → WSS
- `peerEvent("packet")`: route ตาม `RoomPacket.decode(bytes).channel` ไม่ใช่ `link.channel` ของ slot ที่เปิด DC
- `replayAll()`: path ที่ตายต้อง replay journal ของ **ทุก** channel (ไม่ใช่เฉพาะ channel ที่เป็นเจ้าของ slot)
- `publishDirect()`: proved slot เดียวทำให้ทุก channel เป็น direct
- slot ที่ winner ตาย → `endGroupIfDead` ตั้ง retryAt = now+2s → เจาะ path ใหม่เองอัตโนมัติ

ตรวจ: `:app:testDebugUnitTest` → **547 tests / 0 failures (75 suites)**, `RoomClientTest` 7/7 ผ่านโดยไม่ต้องแก้เทสต์ (เพราะ slot 'term' ยังเป็นตัว dial ในเทสต์)

ตรวจสอบที่ทำจริง:

- engine `cargo test -p aixodia-relay` → **10 passed / 0 failed** (เพิ่ม `a_guess_is_never_sprayed_again`, `the_sprayed_sub_takes_the_likeliest_band`), `cargo fmt --check` ผ่าน, ไม่มี warning ใหม่ใน `aixodia-relay`
- app `./gradlew :app:testDebugUnitTest` → **547 tests / 0 failures** (เพิ่ม `aGroupSpraysWhileItsExactDialHasNotConnected`, `aConnectedDialDoesNotRaceASecondSub`; `RoomClientTest` 7/7 ผ่าน)
- **ยังไม่ได้ทดสอบบนเครื่องจริง/deploy**: ต้อง build engine ใหม่ + app ใหม่ แล้วดู `Transport` ทุก channel + `punch=<ms>` ใน debug menu ว่า rpc เป็น P2P และเวลาลดลง

## 4. อาการที่รายงานและสถานะปัจจุบัน

- `rpc` ค้างเป็น WSS ทั้งที่ term/screen/files เป็น P2P: **พบ root cause ในโค้ดแล้ว (ข้อ 3.5 ข้อ 1-2) และแก้แล้ว** — รอทดสอบกับ engine/app build ใหม่บนเครื่องจริง
- Latency แย่กว่า SSH ใน Termux ผ่าน Tailscale (baseline direct ~36ms): **ยังไม่วัดซ้ำหลัง v2**
- Main phone UDP หยุดหลัง 15:16:41Z: สอดคล้องกับกลไกในข้อ 3 แต่ยืนยันสาเหตุสุดท้ายบนเครื่องนั้นไม่ได้เพราะเข้าถึงระยะไกลไม่ได้

## 5. ข้อจำกัดและสิ่งที่ยังไม่ยืนยัน (ทั้งหมดที่เจอ)

### 5.1 ยังไม่ยืนยัน / ค้างอยู่

1. **fix `e43cff3` ทำให้ learn เกิด 6 ครั้งและมี burst PING/DATA สองทิศทางช่วง 16:00–16:04Z แต่ยัง flap** — flap ส่วนใหญ่ที่เห็นหลัง 16:40Z ยืนยันแล้วว่ามาจากสองแอปเตะ session กันตาม grace 30 วิ (ดู 3.1) ไม่ใช่ตัว transport เอง หลัง force-stop test app session นิ่งแต่ main phone (cellular) ไม่ส่ง UDP เลย 4+ นาที ต้องแยกชนิด CGNAT ด้วย capture และเช็ค Transport ในแอปจริงก่อนสรุปว่า channel ใดอยู่บนทางไหน และยังไม่ได้ A/B ยืนยันผลของ endpoint-learning ฝั่ง phone (`88849da`) เพราะต้องใช้ช่วงที่ไม่มีอีกเครื่องแย่ง session2. **public port ที่ STUN คืนมาไม่คงที่** — หลัง restart 15:53 engine publish `172.241.7.165:64342` ทั้งที่ bind โลคัล 40241 ขัดกับสมมติฐาน port-preserving เดิม ชี้ว่า mapping ของ provider เป็น endpoint-dependent/phone-initiated ไปยังพอร์ตที่ publish อาจถูกทิ้งได้แม้ spray reply จะผ่าน3. **hard bound ของเวลาไป P2P ยังไม่มี** ต่อ dial เป็นอิสระต่อกัน การโดนพอร์ตเป็นความน่าจะเป็นภายใต้ NAT ปัจจุบัน4. **sg6 deploy แล้ว** ผ่าน SSH (18:31Z) และยืนยันด้วย `/api/update` = `update:false` ว่า binary เป็น release ล่าสุด (`8b22349c...`, รวม a926be6) — เหลือเพียงทดสอบ P2P บน sg6 จริงแยกต่างหาก5. **main phone ตรวจระยะไกลไม่ได้** ไม่ทราบ `versionName` ที่แสดงจริงบนเครื่องนั้น อย่า overwrite งานนี้ด้วยการเดาว่าอัปเดต/ไม่อัปเดต6. **ยังไม่มี packet capture ยืนยันว่าไม่มี TURN/DERP traffic** (Phase 6 acceptance ของ task.md ยังไม่เสร็จ)7. **ยังไม่ได้ทดสอบจริงทุกเครือข่าย** (cellular หลายค่าย, WiFi หลาย router, NAT rebinding/handover, restart WiFi/app)
### 5.2 ข้อจำกัดเชิงออกแบบที่ยอมรับ/ยังอยู่

7. **Spray ถูกลบทั้งระบบแล้ว** (`3803841`) เพราะวัดได้ว่า spray ทำให้ provider ตัด socket ทิ้งและ prime ไม่ผ่านอีกเลย การเจาะใน topology ที่ priming ไป endpoint ตรง ๆ ไม่ได้ (เช่น symmetric ทั้งสองฝั่ง) จะอยู่ที่ WSS fallback ตามข้อกำหนด หากจะกลับมาทำ spray ต้องเป็นแบบ birthday-paradox มีเพดานแข็งและทดสอบใหม่ ไม่ใช่ sweep เดิม
8. **อัตราสูง ~12800 datagram/s ระหว่าง spray** อาจสร้างภาระ CPU/แบนด์วิดท์และดูผิดปกติต่อ provider ควรมี rate ต่อ destination ที่ทดสอบได้
9. **Replay window reset เมื่อ source address เปลี่ยน** ตามการออกแบบ roaming/reconnect ดังนั้น replay ข้าม address change ยังกันไม่ได้เต็มที่
10. Windows ของ replay แคบ (64 counters) flow ที่ reorder ไกลกว่านั้นจะถูกทิ้ง
11. **Fragmentation ไม่มี retransmission** fragment หาย 1 ชิ้น = packet ทั้งก้อนหาย ต้องพึ่งชั้นบน/replay ของ room เอง
12. **IPv6 ไม่รองรับ**: bind `0.0.0.0`, parse srflx แบบ IPv4 เท่านั้น, STUN parser เป็น IPv4
13. **STUN fallback แบบ egress IP อาจไม่ใช่ public endpoint จริง** (ใช้ร่วมกับ UDP_PORT คงที่) direct อาจใช้ไม่ได้ในเคสนี้และ WSS ต้องรับช่วงต่อ
14. **หลายเครื่องพร้อมกันไม่ได้**: ตั้งใจเครื่องเดียว มี kick session เก่าพร้อม grace 30 วิ (newcomer ถูกปฏิเสธถ้า session เดิมอายุไม่ถึง 30 วิ)
15. **NAT ของ phone เป็นตัวแปรหลัก**: CGNAT (เช่น `1.0.211.91`) กระโดดพอร์ตหลักพันภายในไม่กี่วิ, inbound filtering แบบ endpoint-restricted ต้องให้ engine ส่งก่อนเสมอ
16. **Provider NAT ฝั่ง engine อยู่เหนือการควบคุม**: allocation ของ provider สำหรับ flow ไปยังปลายทางใด ๆ แปรผันตามเวลา priming จึงสำเร็จเป็นบางหน้าต่าง (เมื่อ allocation ตรงกับพอร์ตที่ publish) และเมื่อสำเร็จ flow จะอยู่ต่อเนื่องเพราะ PING ทุก 2 วิรักษา mapping ทั้งสองฝั่งไว้ ถ้า allocation ไม่ตรง ระบบอยู่ที่ WSS fallback และ priming retry จะลองใหม่เรื่อย ๆ จน session จบ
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
