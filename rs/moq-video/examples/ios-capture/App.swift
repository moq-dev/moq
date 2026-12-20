// The app shell for the iOS capture probe: a window for ReplayKit to capture,
// and the probe started once it shows. Its output goes to the console.
import SwiftUI

@_silgen_name("moq_video_ios_capture_probe")
func moqVideoIosCaptureProbe()

@main
struct Probe: App {
    var body: some Scene {
        WindowGroup {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                VStack {
                    Text("moq-video capture probe")
                    Text(context.date, style: .time)
                }
                .font(.largeTitle)
            }
            .onAppear { moqVideoIosCaptureProbe() }
        }
    }
}
