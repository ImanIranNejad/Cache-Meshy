# ‏مخزن نرم‌افزار

‏مخزن، نصب‌کننده‌های منتخب را داخل شبکه نگه می‌دارد تا WinSetly یا اسکریپت
‏مغازه آن‌ها را از LAN دانلود و با فرمان نصب بی‌صدای ثبت‌شده اجرا کند.

## ‏الان چه چیزی کار می‌کند

- ‏ساختار کاتالوگ برای منبع‌های `winget` و `chocolatey` و `manual`.
- ‏رکورد نسخه با نام فایل، اندازه، SHA-256، تاریخ انتشار و source URL اختیاری.
- ‏بررسی هش و اندازه با `cache-meshy verify-catalog`.
- ‏منطق نگه‌داشتن نسخه فعلی و قبلی و prune به شکل dry-run.
- ‏سرو فایل داخل LAN با پشتیبانی Range:

```text
http://<cache-vm>:8080/software/<app-id>/<version>/<filename>
```

‏پیداکردن و دانلود زنده از winget یا Chocolatey هنوز پیاده‌سازی نشده است.
‏فعلاً نصب‌کننده بررسی‌شده را اینجا بگذار:

```text
/var/lib/cache-meshy/software/<app-id>/<version>/<filename>
```

‏و اندازه و SHA-256 واقعی‌اش را در `/etc/cache-meshy/software.toml` ثبت کن.
‏نمونه در `examples/software.toml` ریپو هست.

## ‏بررسی و پاک‌سازی نسخه‌های قدیمی

```bash
sudo cache-meshy verify-catalog
sudo cache-meshy prune-software          # dry run
sudo cache-meshy prune-software --apply  # حذف قدیمی‌تر از فعلی و قبلی
```

‏ترتیب نسخه‌ها با `released_at` و برای تاریخ برابر با ترتیب کاتالوگ مشخص
‏می‌شود. تاریخ‌ها را درست نگه دار.

## ‏رفتار سیستم مشتری

‏MITM و گواهی سفارشی استفاده نمی‌شود. پس اگر مشتری خودش مستقیم
‏`winget install` یا `choco install` بزند، خودکار از این مخزن استفاده
‏نمی‌کند. مسیر پشتیبانی‌شده WinSetly یا اسکریپت نصب مغازه است که فایل دقیق
‏کاتالوگ را از LAN می‌گیرد و قبل از نصب بررسی می‌کند.
