import FSKit
import Foundation
let sem = DispatchSemaphore(value: 0)
FSClient.shared.fetchInstalledExtensions { ids, err in
  if let err { print("error:", err) }
  for i in ids ?? [] { print(i.bundleIdentifier, "enabled=\(i.isEnabled)", i.url.path) }
  sem.signal()
}
sem.wait()
