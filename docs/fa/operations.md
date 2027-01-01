# ‏نگهداری

## ‏وضعیت و log

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/api/metrics
sudo cache-meshy status
journalctl -u cache-meshy -f
sudo tail -f /var/log/cache-meshy/observations.jsonl
```

‏پنل مانیتورینگ در `http://<cache-vm-ip>:8080/` است؛ معنی عددها در
‏[راهنمای مانیتورینگ](monitoring.md) آمده است. شمارنده‌های تجمعی در
‏`/var/lib/cache-meshy/metrics.json` بعد از restart هم می‌مانند. JSONL مشاهده
‏رکورد ماندگار فاز صفر است؛ قبل از رشد بی‌حد، آن را rotate یا بایگانی کن.

## ‏به‌روزرسانی

‏installer را دوباره اجرا کن:

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

‏config، کاتالوگ و داده قبلی حفظ می‌شوند. سرویس restart و health-check می‌شود.

### ‏قانون نسخه‌بندی

‏نسخه‌بندی عمداً محافظه‌کارانه است: به‌روزرسانی‌های کوچک و رفع باگ همیشه فقط
‏عدد patch را بالا می‌برند (`0.0.x`)، حتی اگر به `0.6.99` و بالاتر برسد. عدد
‏minor فقط برای یک قابلیت واقعی یا کار بزرگ عوض می‌شود. نسخه `1.0` برای وقتی
‏است که برنامه مجموعه کامل قابلیت‌های تکمیلی‌اش را کنار هم داشته باشد؛ آن روز
‏هنوز خیلی دور است و تا آن وقت عدد نسخه الکی بالا نمی‌رود.

## ‏حذف و برگشت

```bash
curl -fsSLO https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh
chmod +x install.sh
sudo ./install.sh --uninstall          # نگه‌داشتن config و data
sudo ./install.sh --uninstall --purge  # حذف config و data و log
```

‏برای برگشت شبکه، اول هدایت روتر را غیرفعال کن تا سیستم‌ها مستقیم بروند.
‏بعد Cache-Meshy را متوقف یا حذف کن. با توقف سرویس مخزن نرم‌افزار هم متوقف
‏می‌شود؛ تغییر DNS سیستم‌ها نباید لازم باشد.

## ‏پشتیبان

‏از این مسیرها پشتیبان بگیر:

```text
/etc/cache-meshy/config.toml
/etc/cache-meshy/software.toml
/var/lib/cache-meshy/software/
/var/lib/cache-meshy/metrics.json
/var/lib/cache-meshy/service-state.json
/var/lib/cache-meshy/bin/cache-meshy
/var/lib/cache-meshy/bin/cache-meshy.prev
/var/log/cache-meshy/observations.jsonl
```

‏فایل `service-state.json` وضعیت توقف و نگهداری شبانه را نگه می‌دارد و دو
‏باینری بالا نسخه دقیق در حال اجرا را برمی‌گردانند (کپی CLI در
‏`/usr/local/bin/cache-meshy` با installer تازه می‌شود و پشتیبان جدا لازم
‏ندارد). کش فایل‌های مایکروسافت در `/var/lib/cache-meshy/cache/` (از جمله
‏`quarantine/`) دوباره ساخته می‌شود و پشتیبان لازم ندارد. اگر در config
‏مسیر سفارشی داری، همان مسیرهای سفارشی را پشتیبان بگیر.

## ‏عیب‌یابی

- ‏health داخل ماشین خراب است: اول `journalctl -u cache-meshy -n 100 --no-pager` و بعد `sudo cache-meshy check-config`.
- ‏health داخل ماشین کار می‌کند ولی از LAN نه: فایروال ماشین، جدایی VLAN یا IP اشتباه.
- ‏صفحه پنل باز می‌شود ولی داده نمی‌آید: `/api/metrics` را بررسی کن؛ پاسخ `401`
  ‏یعنی `management_token` اختیاری تنظیم شده و توکن نیست یا اشتباه است.
- ‏پورت 80 از قبل استفاده می‌شود: سرویس وب یا proxy دیگری گوش می‌دهد؛ آن را متوقف کن یا `proxy_listen` و مقصد هدایت روتر را با هم عوض کن.
- ‏cache hit نیست: مطمئن شو درخواست به Cache-Meshy رسیده، میزبان در allowlist است، پاسخ اول کامل و `200` با `Content-Length` بوده و درخواست دوم همان مسیر نرمال‌شده را دارد.
- ‏میزبان ناشناخته رد می‌شود: `unknown_host_policy` روی `reject` است؛ برای تشخیص به `passthrough` برگرد.
- ‏دانلود کش را دور می‌زند: DNS دستی، DNS-over-HTTPS، IPv6، فایل HTTPS یا نبودن مقصد در address-list روتر.
- ‏دیسک پر می‌شود: `cached_bytes` و quota و log مشاهده را بررسی کن؛ فایل pinned در پاک‌سازی quota رد می‌شود.
- آپدیت پنل ناموفق بود یا نسخه جدید درست کار نمی‌کند: باینری قبلی در
  `/var/lib/cache-meshy/bin/cache-meshy.prev` نگه داشته شده است. نسخه جدید
  بعد از ری‌استارت آپدیت خودش را health-check می‌کند و اگر نتواند سرو کند
  خودکار برمی‌گردد؛ باینری‌ای که قبل از این بررسی crash کند برگشت دستی
  می‌خواهد. هیچ‌وقت روی باینری در حال اجرا کپی نکن ‏(`cp` با خطای
  "text file busy" رد می‌شود یا تصویر در حال اجرا را خراب می‌کند)؛ سرویس
  را متوقف کن و با `install` برگردان، یا با `mv` روی آن rename کن:

  ```bash
  sudo systemctl stop cache-meshy
  sudo install -m 0755 -o cache-meshy -g cache-meshy \
    /var/lib/cache-meshy/bin/cache-meshy.prev \
    /var/lib/cache-meshy/bin/cache-meshy
  sudo systemctl start cache-meshy
  ```

  اگر پنل گفت پوشه باینری قابل نوشتن نیست، نصب هنوز چیدمان قدیمی را
  دارد؛ نصب‌کننده یک‌خطی را یک بار دوباره اجرا کن تا مهاجرت انجام شود.
- ‏MISS یا ERROR تکراری در لاگ فعالیت: دکمه **دانلود لاگ تشخیصی** پنل (نمای فعالیت) را بزن و همان یک فایل را بفرست؛ نسخه، تنظیمات بدون رمز، آمار، دلیل MISSها و انتهای لاگ مشاهده با جزئیات خطای upstream داخلش هست. `ERROR-PARTIAL` یعنی اتصال سیستم وسط ارسال قطع شده و حجم ثبت‌شده همان چیزی است که رسیده.
