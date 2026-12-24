#!/usr/bin/env python3
"""Generate the minimal split-SELinux fixture (valid + broken variants).

Run from selinux_checker/tests/fixtures:
    python3 gen_fixtures.py

Each variant is a full copy of the tree containing system/system_ext/product/
vendor/odm roots. Files are plain UTF-8.
"""
import os
import shutil

BASE = os.path.dirname(os.path.abspath(__file__))

PLAT_CIL = """\
(class file (read write open))
(class process (fork))
(classorder (file process))
(sid kernel)
(sidorder (kernel))
(user u)
(role r)
(type system_t)
(type vendor_t)
(type system_data_file)
(type vendor_file)
(category c0)
(categoryorder (c0))
(sensitivity s0)
(sensitivityorder (s0))
(sensitivitycategory s0 (c0))
(userlevel u (s0))
(userrange u ((s0)(s0 (c0))))
(roletype r system_t)
(roletype r vendor_t)
(roletype r system_data_file)
(roletype r vendor_file)
(userrole u r)
(sidcontext kernel (u r system_t ((s0)(s0))))
(typeattribute fs_type)
(typeattribute dev_type)
(typeattribute file_type)
(typeattribute property_type)
(typeattribute service_manager_type)
(typeattribute hwservice_manager_type)
(typeattribute vndservice_manager_type)
(typeattribute coredomain)
(typeattributeset fs_type (system_t system_data_file vendor_file vendor_t))
(typeattributeset dev_type (system_t system_data_file))
(typeattributeset file_type (system_t system_data_file vendor_file vendor_t))
(typeattributeset property_type (system_t))
(typeattributeset service_manager_type (system_t))
(typeattributeset hwservice_manager_type (system_t))
(typeattributeset vndservice_manager_type (system_t))
(typeattributeset coredomain (system_t))
(allow system_t fs_type (file (read write open)))
(allow vendor_t fs_type (file (read write open)))
(allow system_t dev_type (file (read write open)))
(allow system_t file_type (file (read write open)))
(allow vendor_t file_type (file (read write open)))
(allow system_t property_type (file (read write open)))
(allow system_t service_manager_type (file (read write open)))
(allow system_t hwservice_manager_type (file (read write open)))
(allow system_t vndservice_manager_type (file (read write open)))
(allow system_t self (process (fork)))
"""

MAPPING_CIL = """; no platform remapping needed in this minimal fixture
"""

PUB_CIL = """\
(allow system_t vendor_t (file (read)))
"""

VENDOR_CIL = """\
(allow vendor_t system_t (file (read)))
(allow vendor_t self (file (read)))
"""

SYSTEM_EXT_CIL = """\
(allow system_t system_data_file (file (read)))
"""

PRODUCT_CIL = """\
(allow system_t system_data_file (file (write)))
"""

ODM_CIL = """\
(allow vendor_t vendor_file (file (read)))
"""

FILE_CONTEXTS = """\
# platform
/system/bin/foo    u:object_r:system_t:s0
/system/data(/.*)? u:object_r:system_data_file:s0
# vendor
/vendor/bin/bar    u:object_r:vendor_t:s0
/vendor/file       u:object_r:vendor_file:s0
"""

PROPERTY_CONTEXTS = "ro.demo.            u:object_r:system_t:s0\n"

SERVICE_CONTEXTS = "demo_service         u:object_r:system_t:s0\n"

HWSERVICE_CONTEXTS = "demo.hwservice       u:object_r:system_t:s0\n"

VNDSERVICE_CONTEXTS = "demo.vndservice      u:object_r:system_t:s0\n"

SEAPP_CONTEXTS = """\
user=system seinfo=platform domain=system_t
user=system domain=vendor_t
"""

MAC_PERMISSIONS = """\
<?xml version="1.0" encoding="utf-8"?>
<policy>
  <seinfo name="platform" value="1"/>
  <seinfo name="default" value="0"/>
</policy>
"""


def write(root, rel, text, newline="\n"):
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(text.replace("\n", newline).encode("utf-8"))


def make_tree(root, *, broken=None, newline="\n"):
    if os.path.exists(root):
        shutil.rmtree(root)
    parts = ["system", "system_ext", "product", "vendor", "odm"]
    for p in parts:
        os.makedirs(os.path.join(root, p, "etc", "selinux", "mapping"))

    # system
    write(root, "system/etc/selinux/plat_sepolicy.cil", PLAT_CIL, newline)
    write(root, "system/etc/selinux/mapping/30.0.cil", MAPPING_CIL, newline)
    write(root, "system/etc/selinux/mapping/30.0.compat.cil", "; compat\n", newline)
    write(root, "system/etc/selinux/file_contexts", FILE_CONTEXTS, newline)
    write(root, "system/etc/selinux/property_contexts", PROPERTY_CONTEXTS, newline)
    write(root, "system/etc/selinux/service_contexts", SERVICE_CONTEXTS, newline)
    write(root, "system/etc/selinux/hwservice_contexts", HWSERVICE_CONTEXTS, newline)
    write(root, "system/etc/selinux/vndservice_contexts", VNDSERVICE_CONTEXTS, newline)
    write(root, "system/etc/selinux/seapp_contexts", SEAPP_CONTEXTS, newline)
    write(root, "system/etc/selinux/mac_permissions.xml", MAC_PERMISSIONS, newline)
    write(root, "system/build.prop", "ro.build.version.sdk=34\n", newline)

    # system_ext / product
    write(root, "system_ext/etc/selinux/system_ext_sepolicy.cil", SYSTEM_EXT_CIL, newline)
    write(root, "system_ext/etc/selinux/mapping/30.0.cil", "; ext mapping\n", newline)
    write(root, "system_ext/etc/selinux/mapping/30.0.compat.cil", "; ext compat\n", newline)
    write(root, "product/etc/selinux/product_sepolicy.cil", PRODUCT_CIL, newline)
    write(root, "product/etc/selinux/mapping/30.0.cil", "; product mapping\n", newline)

    # vendor
    write(root, "vendor/etc/selinux/plat_sepolicy_vers.txt", "30.0\n", newline)
    write(root, "vendor/etc/selinux/plat_pub_versioned.cil", PUB_CIL, newline)
    write(root, "vendor/etc/selinux/vendor_sepolicy.cil", VENDOR_CIL, newline)

    # odm
    write(root, "odm/etc/selinux/odm_sepolicy.cil", ODM_CIL, newline)

    if broken == "unresolved":
        write(
            root,
            "vendor/etc/selinux/vendor_sepolicy.cil",
            VENDOR_CIL + "(allow vendor_t missing_t (file (read)))\n",
            newline,
        )
    elif broken == "redecl":
        # Duplicate declaration of an existing symbol. Note: secilc is invoked
        # with `-m` (as in init), which tolerates re-declared type/typeattribute
        # symbols (they are merged), so a duplicate `(type ...)` is NOT an
        # error in the real tool. Other symbols (class, user, sid, ...) still
        # produce "Re-declaration of ...". A duplicate class exercises the
        # CilRedecl path with real AOSP flags.
        write(
            root,
            "vendor/etc/selinux/vendor_sepolicy.cil",
            VENDOR_CIL + "(class file (read write open))\n",
            newline,
        )
    elif broken == "redecl_type":
        # Duplicate platform type. Accepted by real secilc because init passes
        # `-m` (multiple-decls); kept as a regression test for that behavior.
        write(
            root,
            "vendor/etc/selinux/vendor_sepolicy.cil",
            VENDOR_CIL + "(type vendor_t)\n",
            newline,
        )
    elif broken == "syntax":
        write(
            root,
            "vendor/etc/selinux/vendor_sepolicy.cil",
            VENDOR_CIL + "(allow vendor_t self (file (read))\n",
            newline,
        )
    elif broken == "neverallow":
        write(
            root,
            "vendor/etc/selinux/vendor_sepolicy.cil",
            VENDOR_CIL + "(neverallow system_t vendor_t (file (write)))\n",
            newline,
        )
        # make the rarely-allowed write rule exist so strict neverallow trips
        write(
            root,
            "system/etc/selinux/plat_sepolicy.cil",
            PLAT_CIL + "(allow system_t vendor_t (file (write)))\n",
            newline,
        )
    elif broken == "ctx":
        write(
            root,
            "system/etc/selinux/file_contexts",
            FILE_CONTEXTS + "/system/bin/bad u:object_r:missing_t:s0\n",
            newline,
        )
        write(
            root,
            "system/etc/selinux/property_contexts",
            PROPERTY_CONTEXTS + "ro.bad. u:object_r:missing_t:s0\n",
            newline,
        )
        write(
            root,
            "system/etc/selinux/hwservice_contexts",
            HWSERVICE_CONTEXTS + "bad.hwservice u:object_r:missing_t:s0\n",
            newline,
        )
    elif broken == "seapp":
        write(
            root,
            "vendor/etc/selinux/seapp_contexts",
            SEAPP_CONTEXTS + "user=system seinfo=platform domain=missing_t\n",
            newline,
        )
    elif broken == "no_mapping":
        os.remove(os.path.join(root, "system/etc/selinux/mapping/30.0.cil"))
    elif broken == "precompiled":
        # Write a fake precompiled policy plus wrong hashes.
        os.makedirs(os.path.join(root, "vendor/etc/selinux"), exist_ok=True)
        write(root, "vendor/etc/selinux/precompiled_sepolicy", "not a real policy\n", newline)
        write(root, "system/etc/selinux/plat_sepolicy_and_mapping.sha256", "0" * 64 + "\n", newline)
        write(
            root,
            "vendor/etc/selinux/precompiled_sepolicy.plat_sepolicy_and_mapping.sha256",
            "1" * 64 + "\n",
            newline,
        )
    elif broken == "multiline":
        # A valid multi-line form with nested parens, followed by a broken
        # multi-line form whose unresolvable type must be commented out as a
        # whole (every line) while keeping the valid form intact.
        text = (
            VENDOR_CIL
            + "(allow vendor_t system_t\n  (file (read))\n)\n"
            + "(allow vendor_t missing_t\n  (file (read)))\n"
        )
        write(root, "vendor/etc/selinux/vendor_sepolicy.cil", text, newline)


def main():
    make_tree(os.path.join(BASE, "valid"))
    for variant in [
        "unresolved",
        "redecl",
        "redecl_type",
        "syntax",
        "neverallow",
        "ctx",
        "seapp",
        "no_mapping",
        "precompiled",
        "multiline",
    ]:
        make_tree(os.path.join(BASE, variant), broken=variant)
    # CRLF copy of the unresolved variant: only the CIL file uses CRLF so the
    # test isolates line-ending preservation in the fixer. (Real checkseapp
    # treats a trailing \r in seapp_contexts as part of the value and would
    # reject an all-CRLF tree.)
    make_tree(os.path.join(BASE, "crlf"), broken="unresolved")
    vendor = os.path.join(BASE, "crlf", "vendor/etc/selinux/vendor_sepolicy.cil")
    with open(vendor, "rb") as f:
        data = f.read()
    with open(vendor, "wb") as f:
        f.write(data.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n"))
    print("generated fixtures")


if __name__ == "__main__":
    main()
