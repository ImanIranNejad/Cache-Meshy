# ‏پیکربندی

‏Config اصلی: ‏`/etc/cache-meshy/config.toml`  
‏کاتالوگ نرم‌افزار: ‏`/etc/cache-meshy/software.toml`

‏ویرایش کن، بررسی کن و بعد سرویس را restart کن:

```bash
sudo nano /etc/cache-meshy/config.toml
sudo cache-meshy check-config
sudo systemctl restart cache-meshy
curl http://127.0.0.1:8080/healthz
```

‏فیلدهای مهم:

- ‏`proxy_listen`: شنونده proxy HTTP، معمولاً `0.0.0.0:80`.
- ‏`management_listen`: شنونده پنل و health و metrics و نرم‌افزار، معمولاً `0.0.0.0:8080`.
- ‏`cache_dir`: محل فایل‌های کش مایکروسافت.
- ‏`software_dir`: فایل‌های نصب‌کننده با ساختار `<app>/<version>/<filename>`.
- ‏`catalog_path`: کاتالوگ نرم‌افزارهای منتخب.
- ‏`observation_log`: log مشاهده فاز صفر و proxy به شکل JSONL.
- ‏`metrics_path`: شمارنده‌های تجمعی ماندگار، جمع میزبان‌ها و رویدادهای اخیر.
- ‏`management_token`: توکن اختیاری پنل، API metrics و دانلود نرم‌افزار.
  ‏`/healthz` باز می‌ماند. حتی با توکن هم 8080 را فقط روی LAN نگه دار.
- ‏`microsoft_hosts`: میزبان دقیق یا الگوی `*.suffix`. wildcard فقط زیردامنه‌ها را می‌گیرد، نه خود دامنه اصلی را.
- ‏`unknown_host_policy`: مقدار `passthrough` میزبان HTTP ناشناخته را بدون کش عبور و ثبت می‌کند؛ `reject` پاسخ 403 می‌دهد. در فاز صفر با `passthrough` شروع کن، مگر اینکه ثابت شده باشد روتر فقط مقصدهای intended را می‌فرستد.
- ‏`quotas`: سقف بایت مایکروسافت، نرم‌افزار و کل داده.
- ‏`background_downloads`: محدودیت رزروشده برای دانلودکننده آینده؛ سرعت خواندن مشتری از کش را کم نمی‌کند.

‏دامنه‌های عمومی وب را به `microsoft_hosts` اضافه نکن. Cache-Meshy پروکسی
‏عمومی وب نیست و نباید open proxy شود. هر دو شنونده را از اینترنت عمومی دور نگه دار.

- ‏`setup_completed`: مقدار `false` ویزارد اولین اجرا را باز می‌کند.
  ‏installer فقط برای کانفیگ کاملاً تازه `false` می‌نویسد؛ نبودن پرچم در
  ‏کانفیگ قدیمی یعنی راه‌اندازی انجام شده است.
- ‏`[nightly]`: شامل `enabled`، ساعت محلی `time` با قالب `HH:MM`،
  ‏`prefetch_urls` صریح و مجاز HTTP مایکروسافت (پیش‌فرض خالی)،
  ‏`refresh_recent` و `refresh_limit`، `verify_all`، `prune_to_quota`،
  ‏`cleanup_tmp_after_hours` و `cleanup_quarantine_after_days`. آدرس KB/درایور
  ‏آینده را نمی‌تواند کشف کند؛ سند مانیتورینگ را ببین.
- ‏تنظیمات ذخیره‌شده از پنل این فایل را اتمیک و بدون کامنت بازنویسی می‌کند.
  ‏مالک فایل کاربر سرویس است (`0600`) چون ممکن است `management_token` داشته
  ‏باشد؛ API تنظیمات هرگز مقدار توکن را برنمی‌گرداند.
