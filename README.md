# DB Clone

แอปสำหรับ Mac และ Windows ที่สแกนหาฐานข้อมูล MySQL / MariaDB ในเครื่อง (XAMPP, MAMP, Laragon, WAMP, Homebrew) แล้วโคลนได้ 3 แบบ:

- **เซิร์ฟเวอร์เดียวกัน**: คัดลอกเป็นฐานข้อมูลใหม่ เช่น `shop` เป็น `shop_copy`
- **เซิร์ฟเวอร์อื่น**: คัดลอกไปเครื่องหรือพอร์ตอื่น
- **ไฟล์ .sql**: นำเข้าต่อได้ด้วย phpMyAdmin หรือคำสั่ง `mysql`

### ย้ายไปเครื่องใหม่

1. **เครื่องเดิม:** กด **ส่งออกเพื่อย้ายเครื่อง** ที่เซิร์ฟเวอร์ แล้วเลือกฐานข้อมูล (เลือกได้หลายตัว) จะได้ไฟล์ `.sql` ไฟล์เดียว
2. **เครื่องใหม่:** ติดตั้ง DB Clone เปิด XAMPP แล้วกด **นำเข้าไฟล์ .sql** หรือลากไฟล์มาวางในหน้าต่าง ฐานข้อมูลทุกตัวจะกลับมาด้วยชื่อเดิม

ตัวนำเข้าใช้กับไฟล์จาก phpMyAdmin และ mysqldump ได้ด้วย (ทั้งแบบฐานข้อมูลเดียวและ `--databases`/`--all-databases`)
ฐานข้อมูลระบบ (`mysql`, `sys` …) และคำสั่ง GTID/replication จะถูกข้าม ผู้ใช้และรหัสผ่านของเครื่องใหม่จึงไม่ถูกแตะ

สิ่งที่คัดลอกไป ได้แก่ โครงสร้างตาราง ข้อมูลทุกแถว (รวม BLOB, BIT, ภาษาไทย, อีโมจิ) view (เรียงตามลำดับที่ต้องพึ่งพากัน) trigger และ procedure/function
ระบบจะลบ `DEFINER` ออก ข้าม generated column (ปลายทางคำนวณเอง) และถ้าปลายทางเป็น MariaDB ที่ไม่รู้จัก collation `utf8mb4_0900_*` ระบบจะเปลี่ยนเป็นแบบที่ใกล้เคียงให้
ถ้าโคลนล้มเหลวหรือกดหยุดกลางทาง ระบบจะลบฐานข้อมูลหรือไฟล์ที่สร้างค้างไว้

## พัฒนา

```sh
npm install
npm run dev          # เปิดแอปแบบ dev
cd src-tauri && cargo test --lib
# ทดสอบกับเซิร์ฟเวอร์จริง (โคลน DB ชื่อ shop ไปเป็น shop_copy และเป็นไฟล์):
DBCLONE_TEST_PORT=3306 DBCLONE_TEST_DB=shop cargo test --test live_clone -- --nocapture
# ย้ายเครื่อง: ส่งออก shop+blog จากพอร์ตแรก แล้วนำเข้าที่พอร์ตที่สอง (เครื่องใหม่)
DBCLONE_TEST_PORT=3307 DBCLONE_TEST_PORT2=3309 cargo test --test live_clone move_ -- --nocapture
```

## อัปเดตอัตโนมัติ (แบบเดียวกับ Petal)

แอปจะตรวจ `latest.json` จาก `AImunich20/dbclone-releases` (releases/latest) ตอนเปิดแอปและทุก 24 ชั่วโมง
ถ้ามีเวอร์ชันใหม่จะแสดงแถบแจ้งเตือน กดเพื่อดาวน์โหลด ตรวจลายเซ็นด้วย public key ที่ฝังอยู่ในแอป ติดตั้ง แล้วเปิดแอปใหม่

ปล่อยเวอร์ชันใหม่: **push ขึ้น `main`** แล้ว GitHub Actions จะ build ทั้ง Mac (Apple Silicon + Intel) และ Windows เซ็นไฟล์ แล้วสร้าง release ให้โดยอัตโนมัติ
ถ้าไม่ต้องการออก release ให้ใส่ `[skip release]` ในข้อความ commit ส่วนถ้าต้องการขึ้นเวอร์ชัน minor/major ให้แก้ค่า `version` ใน `package.json`

ตั้งค่าครั้งแรก:
1. สร้าง repo สาธารณะชื่อ `AImunich20/dbclone-releases`
2. ใน repo ของซอร์สโค้ด ตั้ง secrets 2 ตัว:
   - `TAURI_SIGNING_PRIVATE_KEY` = เนื้อหาไฟล์ `~/.tauri/dbclone.key`
   - `RELEASES_TOKEN` = token ที่มีสิทธิ์สร้าง release ใน `dbclone-releases`

> เก็บ `~/.tauri/dbclone.key` ไว้ให้ดี ถ้ากุญแจนี้หาย แอปที่ติดตั้งไปแล้วจะรับอัปเดตต่อไม่ได้

ลิงก์ดาวน์โหลดถาวร: `https://github.com/AImunich20/dbclone-releases/releases/latest/download/DBClone.dmg` (Apple Silicon), `DBClone-Intel.dmg`, `DBClone-Setup.exe`
