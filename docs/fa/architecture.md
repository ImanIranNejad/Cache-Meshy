# ‏معماری و وضعیت

‏Cache-Meshy یک crate کوچک Rust با ماژول‌های جدا است:

- ‏`config`: پیکربندی TOML، quota، allowlist و محدودیت‌ها.
- ‏`allowlist`: تطبیق دقیق و wildcard میزبان‌های مایکروسافت.
- ‏`cache_key`: کلید قطعی از service و میزبان و مسیر نرمال‌شده و query غیرحساس؛ هویت اختیاری طول و ETag و last-modified.
- ‏`store`: ذخیره فایل کامل با metadata JSON، خواندن Range، پاک‌سازی LRU بر اساس quota و محافظت از فایل pinned.
- ‏`server`: شنونده‌های proxy و مدیریت HTTP با thread جدا برای هر اتصال.
- ‏`software`: اعتبارسنجی کاتالوگ، بررسی هش و نگه‌داری نسخه‌ها.
- ‏`observation`: log مشاهده JSONL فقط‌افزودنی با پنهان‌کردن query.

## ‏پیاده‌سازی شده

- ‏proxy ‏HTTP برای GET و HEAD، به شکل absolute-form و origin-form.
- ‏سیاست عبور یا رد میزبان ناشناخته.
- ‏کش فایل کامل مایکروسافت، Range hit و یکی‌کردن دانلود هم‌زمان.
- ‏health و status، سرو نرم‌افزار داخل LAN و بررسی‌های CLI.
- ‏installer یک‌فرمانی Debian/Ubuntu با اولویت Release بررسی‌شده و ساخت از سورس در نبود Release.

## ‏هنوز پیاده‌سازی نشده

- ‏خواندن فایل نیمه‌پر هنگام دانلود اول.
- ‏ذخیره sparse و block-map.
- ‏پیداکردن و دانلود زمان‌بندی‌شده زنده از winget و Chocolatey.
- ‏داشبورد، Web UI، احراز هویت و شناختن توسط WinSetly.
- ‏پشتیبانی سونی و PlayStation.

## ‏هنوز روی شبکه واقعی ثابت نشده

- ‏فایل‌های واقعی Windows Update و درایور روی شبکه مغازه.
- ‏هدایت OpenWrt یا MikroTik، رفتار fail-open و مسیر برگشت.
- ‏کارایی با پنج سیستم مشتری هم‌زمان.
- ‏installer روی ماشین مجازی تمیز مغازه.
