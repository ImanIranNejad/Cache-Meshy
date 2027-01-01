include $(TOPDIR)/rules.mk
PKG_NAME:=cache-meshy-router
PKG_VERSION:=0.7.0
PKG_RELEASE:=1
PKG_LICENSE:=LicenseRef-Cache-Meshy
include $(INCLUDE_DIR)/package.mk
define Package/cache-meshy-router
  SECTION:=net
  CATEGORY:=Network
  TITLE:=MeshyGate core (Cache-Meshy steering)
  DEPENDS:=+dnsmasq-full +firewall4
  PKGARCH:=all
endef
define Package/cache-meshy-router/conffiles
/etc/config/cache-meshy
endef
define Build/Compile
endef
define Package/cache-meshy-router/install
	$(INSTALL_DIR) $(1)/etc/config $(1)/etc/init.d $(1)/usr/libexec/cache-meshy $(1)/usr/libexec/rpcd
	$(INSTALL_CONF) ./files/etc/config/cache-meshy $(1)/etc/config/
	$(INSTALL_BIN) ./files/etc/init.d/cache-meshy $(1)/etc/init.d/
	$(INSTALL_BIN) ./files/usr/libexec/cache-meshy/apply $(1)/usr/libexec/cache-meshy/
	$(INSTALL_BIN) ./files/usr/libexec/cache-meshy/healthcheck $(1)/usr/libexec/cache-meshy/
	$(INSTALL_DATA) ./files/usr/libexec/cache-meshy/common.sh $(1)/usr/libexec/cache-meshy/
	$(INSTALL_BIN) ./files/usr/libexec/rpcd/cache-meshy $(1)/usr/libexec/rpcd/
endef
define Package/cache-meshy-router/postinst
#!/bin/sh
[ -n "$$IPKG_INSTROOT" ] || { /etc/init.d/cache-meshy enable; }
exit 0
endef
$(eval $(call BuildPackage,cache-meshy-router))
