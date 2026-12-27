import XCTest

@testable import Moq

final class URLTests: XCTestCase {
    func testURLHelpers() throws {
        XCTAssertEqual(try redactURL("https://user:pass@[::1]:8443/room?jwt=secret#frag"), "https://[::1]:8443/room")
        XCTAssertEqual(try extractJWT("https://relay/?jwt=&jwt=first&jwt=second"), "first")
        XCTAssertNil(try extractJWT("https://relay/?jwt="))
        XCTAssertThrowsError(try extractJWT("bad?jwt=secret"))
    }
}
