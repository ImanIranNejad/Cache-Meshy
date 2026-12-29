# ‏راهنمای روتر

> ‏دستورهای روتر در این صفحه نمونه‌هایی برای تطبیق‌اند، نه قانون آماده کپی در
> ‏شبکه اصلی. روی شبکه مغازه به‌صورت زنده تست نشده‌اند. اول از config روتر
> ‏پشتیبان بگیر و با یک سیستم تست کن.

## ‏نقطه شروع فعلی: مودم ADSL به‌عنوان سرور DHCP

‏الان چه چیزی کار می‌کند:

- ‏نصب Cache-Meshy روی ماشین مجازی و گرفتن DHCP reservation یا IP ثابت خارج از محدوده DHCP مودم. حدس نزن کدام مودم DHCP است؛ مودمی را بررسی کن که واقعاً lease می‌دهد.
- ‏دانلود مخزن نرم‌افزار از `http://<cache-vm>:8080/software/...`.
- ‏health و status از داخل LAN.
- ‏تست HTTP proxy صریح از یک سیستم.
- ‏log مشاهده فاز صفر در حالت proxy صریح.

‏مودم ADSL معمولی معمولاً این کارها را امن انجام نمی‌دهد:

- ‏ساختن address-list مقصد از پاسخ DNS مایکروسافت.
- ‏فرستادن فقط TCP/80 به مقصدهای مشخص مایکروسافت.
- ‏حذف خود ماشین کش از قانون هدایت.
- ‏گذاشتن کش در subnet یا VLAN جدا با مسیر برگشت NAT درست.
- ‏health-check کش و fail-open خودکار.

‏کش شفاف مایکروسافت را فقط با مودم قول نده. DNS مودم را به Cache-Meshy
‏تغییر نده؛ Cache-Meshy سرور DNS نیست.

## ‏طرح لازم برای حالت شفاف

1. ‏سیستم‌ها از روتر DNS بگیرند تا روتر آدرس مقصدهای مایکروسافت را یاد بگیرد. DNS دستی و DNS-over-HTTPS می‌توانند هدایت را دور بزنند.
2. ‏فقط TCP/80 به مقصدهای مجاز مایکروسافت به کش فرستاده شود.
3. ‏ترافیک خود ماشین کش حذف شود، وگرنه حلقه درست می‌شود.
4. ‏کش در subnet یا VLAN جدا باشد، یا مسیر برگشت دیگری ثابت شده باشد. DNAT ساده به IP کش در همان subnet مشتری می‌تواند پاسخ را خراب کند، چون مشتری منتظر IP مبدأ مایکروسافت است.
5. ‏IPv6 برای سیستم‌های مربوط مدیریت یا خاموش شود؛ وگرنه سیستم dual-stack ممکن است هدایت IPv4 را دور بزند.
6. ‏health-check هنگام خاموشی Cache-Meshy هدایت را بردارد. دانلود در حال انجام ممکن است یک بار قطع و مستقیم وصل شود.
7. ‏TCP 8080 مدیریتی فقط داخل LAN و ترجیحاً فقط برای مدیر باشد.

## ‏OpenWrt روی کامپیوتر قدیمی: مفهوم

‏OpenWrt می‌تواند با dnsmasq و `nftset` آدرس‌های حل‌شده مایکروسافت را داخل
‏set ‏nftables بگذارد و بعد قانون dstnat فقط TCP/80 همان set را به subnet کش
‏بفرستد. syntax دقیق به نسخه OpenWrt و ساختار فایروال بستگی دارد.

‏قطعه‌های مفهومی برای تطبیق:

```text
# dnsmasq: populate an nftables set for selected domains
nftset=/windowsupdate.com/4#inet#fw4#cache_dst
nftset=/delivery.mp.microsoft.com/4#inet#fw4#cache_dst

# nftables/firewall: redirect only TCP/80, excluding the cache itself
# tcp dport 80, ip daddr @cache_dst, ip saddr != <cache-ip>
# -> dnat to <cache-ip>:80
```

‏قانون ساخته‌شده را با `nft list ruleset` بررسی کن، با یک سیستم تست کن و
‏health-check بگذار که وقتی `http://<cache-ip>:8080/healthz` جواب نداد، فقط
‏قانون هدایت را حذف یا غیرفعال کند.

## ‏MikroTik RouterOS: مفهوم

‏RouterOS 7 می‌تواند پاسخ DNS نام‌های مشخص را به firewall address-list اضافه
‏کند. شکل نمونه برای تطبیق:

```routeros
/ip dns static
add name=windowsupdate.com type=FWD match-subdomain=yes address-list=cache-dst
add name=delivery.mp.microsoft.com type=FWD match-subdomain=yes address-list=cache-dst

/ip firewall nat
add chain=dstnat protocol=tcp dst-port=80 dst-address-list=cache-dst \
    src-address=!10.20.0.2 action=dst-nat to-addresses=10.20.0.2 to-ports=80 \
    comment="Cache-Meshy Microsoft HTTP"
```

‏به جای `10.20.0.2` آدرس کش در subnet جداگانه‌اش را بگذار. سیستم‌ها باید از
‏MikroTik ‏DNS بگیرند. Netwatch یا health-check معادل بگذار که هنگام خرابی
‏health کش فقط همین قانون NAT را غیرفعال و بعد از برگشت سرویس فعال کند.

## ‏بررسی درستی

1. ‏سایت‌های عمومی، DNS و HTTPS با هدایت فعال کار کنند.
2. ‏دانلود اول آپدیت یا درایور در log مقدار `MISS` یا `MISS-STORED` داشته باشد.
3. ‏سیستم دوم همان فایل را با `HIT` و سرعت محسوس بیشتر بگیرد.
4. ‏با توقف Cache-Meshy، دانلودهای جدید بعد از fail-open مستقیم بروند.
5. ‏کارت‌خوان، سیستم‌های مغازه و Wi-Fi مهمان تحت تأثیر قرار نگیرند.

## ‏برگشت

‏فقط قانون هدایت NAT و پرکردن address-list را غیرفعال یا حذف کن. DNS و
‏gateway سیستم‌ها را همان قبلی نگه دار. Cache-Meshy می‌تواند برای مخزن
‏نرم‌افزار روشن بماند، یا با `sudo systemctl stop cache-meshy` متوقف شود.
