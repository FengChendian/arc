"""Generate matching entitlements and Info.plists for the two signed bundles."""
import os
import plistlib
import re
import sys
from pathlib import Path

app = Path(sys.argv[1]) / "Contents"
ext = app / "PlugIns/ArcFileProvider.appex/Contents"
team = os.environ["ARC_TEAM_ID"]
bundle = os.environ["ARC_BUNDLE_ID"]
group = os.environ.get("ARC_GROUP_ID", "group." + bundle)
if not re.fullmatch("[A-Z0-9]{10}", team) or not re.fullmatch("[A-Za-z0-9.-]+", bundle):
    raise SystemExit("Invalid team or bundle identifier")
access = f"{team}.{bundle}"
version = sys.argv[2]

for target, executable, identifier in [
    (app, "Arc", bundle),
    (ext, "ArcFileProvider", bundle + ".FileProvider"),
]:
    info = dict(
        CFBundleExecutable=executable, CFBundleName=executable,
        CFBundleDisplayName="Arc", CFBundleIdentifier=identifier,
        CFBundleInfoDictionaryVersion="6.0", CFBundleDevelopmentRegion="zh_CN",
        CFBundleShortVersionString=version, CFBundleVersion=version,
        CFBundlePackageType="XPC!" if target == ext else "APPL",
        LSMinimumSystemVersion="15.0", ArcAppGroup=group, ArcKeychainGroup=access,
    )
    entitlements = {
        "com.apple.application-identifier": f"{team}.{identifier}",
        "com.apple.developer.team-identifier": team,
        "com.apple.security.application-groups": [group],
        "keychain-access-groups": [access],
        "com.apple.security.network.client": True,
        "com.apple.security.app-sandbox": True,
    }
    if target == ext:
        info["NSExtension"] = dict(
            NSExtensionPointIdentifier="com.apple.fileprovider-nonui",
            NSExtensionPrincipalClass="ArcFileProvider",
            NSExtensionFileProviderDocumentGroup=group,
            NSExtensionFileProviderSupportsEnumeration=True,
        )
    else:
        info.update(NSHighResolutionCapable=True, NSPrincipalClass="NSApplication",
                    CFBundleIconFile="Arc.icns")
        entitlements["com.apple.security.files.user-selected.read-write"] = True
    (target / "Info.plist").write_bytes(plistlib.dumps(info))
    (app.parent.parent / (executable + ".entitlements")).write_bytes(plistlib.dumps(entitlements))
