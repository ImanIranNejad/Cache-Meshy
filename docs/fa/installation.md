# ‏نصب

## ‏پیش‌نیازها

- ‏ماشین مجازی Debian یا Ubuntu. installer توزیع‌های دیگر را رد می‌کند.
- ‏دسترسی اینترنت برای نصب و به‌روزرسانی اول.
- ‏IP ثابت یا DHCP reservation برای ماشین مجازی.
- ‏شروع پیشنهادی: ۲ پردازنده مجازی، ۴ گیگابایت RAM و حدود ۳۰۰ گیگابایت NVMe برای داده کش.
- ‏دسترسی فقط از LAN به TCP 8080. پورت TCP 80 برای proxy است.

## ‏یک فرمان

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

‏این فرمان چه کار می‌کند:

1. ‏Debian یا Ubuntu و معماری پردازنده را تشخیص می‌دهد.
2. ‏فقط پیش‌نیازهای نصب‌نشده را نصب می‌کند.
3. ‏آخرین باینری Release را امتحان و با `SHA256SUMS` بررسی می‌کند.
4. ‏اگر Release قابل استفاده نباشد، ریپو را clone و از سورس می‌سازد. Rust و
   ‏ابزار build فقط برای همین حالت نصب می‌شوند.
5. ‏کاربر و گروه سیستمی `cache-meshy` را می‌سازد.
6. ‏پوشه‌های `/etc/cache-meshy` و `/var/lib/cache-meshy` و
   ‏`/var/log/cache-meshy` را آماده می‌کند.
7. ‏`/usr/local/bin/cache-meshy` را نصب می‌کند.
8. ‏config و کاتالوگ را فقط وقتی می‌نویسد که از قبل وجود نداشته باشند.
9. ‏سرویس `cache-meshy.service` را نصب، فعال و restart می‌کند.
10. ‏منتظر پاسخ `GET /healthz` می‌ماند و آدرس پنل، مسیرها و قدم بعدی روتر را چاپ می‌کند.

‏اجرای دوباره همین فرمان باینری و سرویس را به‌روز می‌کند و config، کاتالوگ و
‏داده کش را نگه می‌دارد.

## ‏گزینه‌ها

‏اگر می‌خواهی اول اسکریپت را ببینی یا گزینه بدهی:

```bash
curl -fsSLO https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh
chmod +x install.sh
sudo ./install.sh --dry-run
sudo ./install.sh --update
sudo ./install.sh --open-firewall
sudo ./install.sh --uninstall
sudo ./install.sh --uninstall --purge
```

‏گزینه `--open-firewall` فقط وقتی UFW از قبل فعال باشد قانون عوض می‌کند و
‏TCP 80 و 8080 را باز می‌کند؛ بعدش اگر ماشین از شبکه نامطمئن قابل دسترسی است،
‏8080 را به آدرس‌های مطمئن LAN محدود کن. بدون این گزینه، installer فایروال را
‏دست نمی‌زند.

## ‏بررسی اول

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/healthz
curl http://127.0.0.1:8080/api/metrics
sudo cache-meshy check-config
sudo cache-meshy status
journalctl -u cache-meshy -n 100 --no-pager
```

‏پنل مانیتورینگ در `http://<cache-vm-ip>:8080/` است. از یک سیستم دیگر داخل
‏LAN، به جای `127.0.0.1` IP ثابت ماشین کش را بگذار.
‏اگر health داخل خود ماشین کار می‌کند ولی از LAN نه، فایروال ماشین و جدا بودن
‏VLANها را بررسی کن.
فایل‌های ریلیز `cache-meshy-linux-x86_64` و `cache-meshy-linux-aarch64` نام دارند و همراه فایل `SHA256SUMS` با قالب استاندارد `sha256sum` (هر خط: `<sha256>  <filename>`) منتشر می‌شوند. نصب‌کننده فایل متناسب با معماری ماشین را از آخرین ریلیز می‌گیرد و اگر بررسی چک‌سام رد شود، از آن استفاده نمی‌کند.
