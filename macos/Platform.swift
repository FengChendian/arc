import Foundation
import FileProvider
import Security

@_cdecl("arc_container")
public func arcContainer(_ output: UnsafeMutablePointer<UInt8>, _ size: Int) -> Int {
    guard let group = Bundle.main.object(forInfoDictionaryKey: "ArcAppGroup") as? String,
          let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
    else { return -1 }
    let bytes = Data(url.path.utf8)
    guard bytes.count <= size else { return -1 }
    bytes.copyBytes(to: output, count: bytes.count)
    return bytes.count
}

@_cdecl("arc_keychain")
public func arcKeychain(_ op: Int32, _ id: UnsafePointer<CChar>,
                        _ bytes: UnsafeMutablePointer<UInt8>, _ len: Int) -> Int {
    guard let group = Bundle.main.object(forInfoDictionaryKey: "ArcKeychainGroup") as? String else { return -1 }
    var query: [CFString: Any] = [
        kSecClass: kSecClassGenericPassword,
        kSecUseDataProtectionKeychain: true,
        kSecAttrAccessGroup: group,
        kSecAttrService: "ArcSync/S3",
        kSecAttrAccount: String(cString: id),
        kSecAttrSynchronizable: false
    ]
    switch op {
    case 1:
        query[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        query[kSecValueData] = Data(bytes: bytes, count: len)
        return SecItemAdd(query as CFDictionary, nil) == errSecSuccess ? 0 : -1
    case 2:
        query[kSecReturnData] = true
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data, data.count <= len else { return -1 }
        data.copyBytes(to: bytes, count: data.count)
        return data.count
    case 3:
        let status = SecItemDelete(query as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound ? 0 : -1
    default: return -1
    }
}

// The Rust job runs on a background thread. Never hold the domain state
// lock while waiting for the system to enumerate a newly added domain.
@_cdecl("arc_domain")
public func arcDomain(_ id: UnsafePointer<CChar>, _ name: UnsafePointer<CChar>, _ remove: Bool) -> Int32 {
    let identifier = NSFileProviderDomainIdentifier(rawValue: String(cString: id))
    let title = String(cString: name)
    let done = DispatchSemaphore(value: 0)
    var status: Int32 = 1
    func finish(_ code: Int32) { status = code; done.signal() }
    NSFileProviderManager.getDomainsWithCompletionHandler { domains, error in
        guard error == nil else { finish(1); return }
        let found = domains.first { $0.identifier == identifier }
        if remove {
            guard let domain = found else { finish(0); return }
            NSFileProviderManager.remove(domain, mode: .preserveDirtyUserData) { _, err in
                finish(err == nil ? 0 : 1)
            }
        } else if let domain = found {
            guard domain.userEnabled else { finish(2); return }
            guard let manager = NSFileProviderManager(for: domain) else { finish(1); return }
            manager.signalEnumerator(for: .workingSet) { err in finish(err == nil ? 0 : 1) }
        } else {
            let domain = NSFileProviderDomain(identifier: identifier, displayName: title)
            NSFileProviderManager.add(domain) { err in finish(err == nil ? 0 : 1) }
        }
    }
    guard done.wait(timeout: .now() + 60) == .success else { return 1 }
    return status
}
