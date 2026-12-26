// A still window for the cursor tests, run by osascript. It prints its number
// and keeps the NSCursor named by its argument, or none for "hidden".
ObjC.import("Cocoa");

// biome-ignore lint/correctness/noUnusedVariables: osascript calls it with its arguments
function run([cursor]) {
	const app = $.NSApplication.sharedApplication;
	app.setActivationPolicy($.NSApplicationActivationPolicyRegular);
	const window = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer(
		$.NSMakeRect(200, 200, 401, 301),
		$.NSWindowStyleMaskTitled,
		$.NSBackingStoreBuffered,
		false,
	);
	window.animationBehavior = $.NSWindowAnimationBehaviorNone;
	window.title = "moq cursor test";
	window.level = $.NSFloatingWindowLevel;
	window.makeKeyAndOrderFront(null);
	app.activateIgnoringOtherApps(true);

	const wait = (seconds) => $.NSRunLoop.currentRunLoop.runUntilDate($.NSDate.dateWithTimeIntervalSinceNow(seconds));
	wait(1);
	if (cursor === "hidden") $.NSCursor.hide;
	const line = $(`${window.windowNumber}\n`).dataUsingEncoding($.NSUTF8StringEncoding);
	$.NSFileHandle.fileHandleWithStandardOutput.writeData(line);
	for (;;) {
		if (cursor !== "hidden") $.NSCursor[cursor].set;
		wait(0.1);
	}
}
