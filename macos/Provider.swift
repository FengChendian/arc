import Foundation
import FileProvider
import UniformTypeIdentifiers

private typealias ID = NSFileProviderItemIdentifier

private func failure(_ code: NSFileProviderError.Code) -> NSError {
    NSError(domain: NSFileProviderErrorDomain, code: code.rawValue)
}

private func key(_ id: ID) -> String {
    if id == .rootContainer { return "root" }
    if id == .workingSet { return "working" }
    return id.rawValue
}

private struct Record: Decodable {
    let id: String
    let parent: String
    let name: String
    let folder: Bool
    let version: String
    let size: UInt64
    let changed: UInt64
}

private final class Item: NSObject, NSFileProviderItem {
    let record: Record
    init(_ record: Record) { self.record = record }
    var itemIdentifier: ID { record.id == "root" ? .rootContainer : ID(rawValue: record.id) }
    var parentItemIdentifier: ID { record.parent == "root" ? .rootContainer : ID(rawValue: record.parent) }
    var filename: String { record.name }
    var documentSize: NSNumber? { record.folder ? nil : NSNumber(value: record.size) }
    var contentType: UTType {
        if record.folder { return .folder }
        return UTType(filenameExtension: (filename as NSString).pathExtension) ?? .data
    }
    var itemVersion: NSFileProviderItemVersion {
        NSFileProviderItemVersion(contentVersion: Data(record.version.utf8),
            metadataVersion: Data(String(record.changed).utf8))
    }
    var capabilities: NSFileProviderItemCapabilities {
        if itemIdentifier == .rootContainer { return [.allowsContentEnumerating, .allowsAddingSubItems] }
        var caps: NSFileProviderItemCapabilities = [.allowsDeleting, .allowsRenaming, .allowsReparenting]
        if record.folder {
            caps.formUnion([.allowsContentEnumerating, .allowsAddingSubItems])
        } else {
            caps.formUnion([.allowsReading, .allowsWriting, .allowsEvicting])
        }
        return caps
    }
}

private struct Reply: Decodable {
    let error: String?
    let item: Record?
    let items: [Record]?
    let deleted: [String]?
    let anchor: String?

    func single() throws -> Item {
        guard let record = item else { throw failure(.noSuchItem) }
        return Item(record)
    }
    func cursor() throws -> NSFileProviderSyncAnchor {
        guard let a = anchor else { throw failure(.syncAnchorExpired) }
        return NSFileProviderSyncAnchor(rawValue: Data(a.utf8))
    }
}

private final class Client {
    let domain: NSFileProviderDomain
    let queue: DispatchQueue
    init(_ domain: NSFileProviderDomain) {
        self.domain = domain
        self.queue = DispatchQueue(label: "Arc.Provider." + domain.identifier.rawValue, qos: .utility)
    }

    func call(_ op: String, _ params: [String: Any]) throws -> Reply {
        var query = params
        query["domain"] = domain.identifier.rawValue
        query["op"] = op
        let input = try JSONSerialization.data(withJSONObject: query)
        guard let raw = String(decoding: input, as: UTF8.self).withCString({ arc_request($0) })
        else { throw failure(.serverUnreachable) }
        defer { arc_free(raw) }
        let result = try JSONDecoder().decode(Reply.self, from: Data(String(cString: raw).utf8))
        switch result.error {
        case nil: return result
        case "missing": throw failure(.noSuchItem)
        case "auth": throw failure(.notAuthenticated)
        case "expired": throw failure(.syncAnchorExpired)
        case "invalid": throw CocoaError(.fileWriteInvalidFileName)
        case "exists": throw failure(.filenameCollision)
        case "excluded":
            throw CocoaError(.fileWriteNoPermission, userInfo: [
                NSLocalizedDescriptionKey: "操作涉及被排除的文件，请先调整 .ignore 规则。"
            ])
        case "stale":
            signal()
            throw failure(.versionNoLongerAvailable)
        default: throw failure(.serverUnreachable)
        }
    }
    func signal() {
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
    }
    func run<T>(_ work: @escaping () throws -> T, _ done: @escaping (T?, Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        queue.async {
            do {
                if progress.isCancelled { throw CocoaError(.userCancelled) }
                let value = try work()
                progress.completedUnitCount = 1
                done(value, nil)
            } catch { done(nil, error) }
        }
        return progress
    }
}

private final class Enumerator: NSObject, NSFileProviderEnumerator {
    let client: Client
    let container: String
    init(_ client: Client, _ id: ID) { self.client = client; container = key(id) }
    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        client.queue.async {
            do {
                let reply = try self.client.call("list", ["id": self.container])
                let items = reply.items ?? []
                for start in stride(from: 0, to: items.count, by: 256) {
                    observer.didEnumerate(items[start..<min(start + 256, items.count)].map(Item.init))
                }
                observer.finishEnumerating(upTo: nil)
            } catch { observer.finishEnumeratingWithError(error) }
        }
    }
    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        client.queue.async { completionHandler(try? self.client.call("anchor", [:]).cursor()) }
    }
    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        client.queue.async {
            do {
                let reply = try self.client.call("changes", [
                    "id": self.container, "anchor": String(decoding: anchor.rawValue, as: UTF8.self)
                ])
                let cursor = try reply.cursor()
                if let deleted = reply.deleted, !deleted.isEmpty {
                    observer.didDeleteItems(withIdentifiers: deleted.map { ID(rawValue: $0) })
                }
                if let items = reply.items, !items.isEmpty { observer.didUpdate(items.map(Item.init)) }
                observer.finishEnumeratingChanges(upTo: cursor, moreComing: false)
            } catch { observer.finishEnumeratingWithError(error) }
        }
    }
}

@objc(ArcFileProvider)
final class ArcFileProvider: NSObject, NSFileProviderReplicatedExtension {
    private let client: Client
    required init(domain: NSFileProviderDomain) { client = Client(domain) }
    func invalidate() {}

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                    request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer { throw failure(.noSuchItem) }
        return Enumerator(client, containerItemIdentifier)
    }

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        client.run({ [client] in
            if identifier == .rootContainer {
                return Item(Record(id: "root", parent: "root", name: client.domain.displayName,
                                   folder: true, version: "root", size: 0, changed: 0))
            }
            return try client.call("item", ["id": key(identifier)]).single()
        }) { completionHandler($0, $1) }
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier,
                       version requestedVersion: NSFileProviderItemVersion?, request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        client.run({ [client] () throws -> (URL, Item) in
            guard let manager = NSFileProviderManager(for: client.domain) else { throw failure(.providerNotFound) }
            let target = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
            var params = ["id": key(itemIdentifier), "path": target.path]
            if let version = requestedVersion {
                params["version"] = String(decoding: version.contentVersion, as: UTF8.self)
            }
            do { return (target, try client.call("fetch", params).single()) }
            catch { try? FileManager.default.removeItem(at: target); throw error }
        }) { pair, error in completionHandler(pair?.0, pair?.1, error) }
    }

    private func write(_ item: NSFileProviderItem, version: NSFileProviderItemVersion?,
                       fields: NSFileProviderItemFields, url: URL?,
                       completion: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        client.run({ [client] in
            let type: UTType? = item.contentType
            let folder = type?.conforms(to: .folder) == true
            guard type?.conforms(to: .symbolicLink) != true else { throw CocoaError(.fileWriteUnsupportedScheme) }
            var params: [String: Any] = [
                "parent": key(item.parentItemIdentifier), "name": item.filename, "folder": folder
            ]
            if let base = version {
                params["id"] = key(item.itemIdentifier)
                params["version"] = String(decoding: base.contentVersion, as: UTF8.self)
            }
            if !folder && (version == nil || fields.contains(.contents)) {
                guard let url else { throw CocoaError(.fileReadNoSuchFile) }
                params["path"] = url.path
            }
            let saved = try client.call(version == nil ? "create" : "modify", params).single()
            client.signal()
            return saved
        }) { saved, error in completion(saved, error == nil ? [] : fields, false, error) }
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields,
                    contents url: URL?, options: NSFileProviderCreateItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        write(itemTemplate, version: nil, fields: fields, url: url, completion: completionHandler)
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
                    changedFields: NSFileProviderItemFields, contents newContents: URL?,
                    options: NSFileProviderModifyItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        write(item, version: version, fields: changedFields, url: newContents, completion: completionHandler)
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions, request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        client.run({ [client] in
            _ = try client.call("delete", ["id": key(identifier),
                "version": String(decoding: version.contentVersion, as: UTF8.self),
                "recursive": options.contains(.recursive)])
            client.signal()
        }) { _, error in completionHandler(error) }
    }
}
