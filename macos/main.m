// FountainDive Dock launcher. A fixed compiled binary, so macOS privacy
// approvals (Input Monitoring, Accessibility, Screen Recording, Microphone)
// match it and survive rebuilds of the engine. It stays the parent of the
// engine, which inherits its approvals, and runs launch.sh.
#import <Cocoa/Cocoa.h>
#import <ApplicationServices/ApplicationServices.h>
#include <spawn.h>
#include <signal.h>
#include <sys/wait.h>
extern char **environ;
static pid_t child = 0;

@interface Delegate : NSObject <NSApplicationDelegate>
@end
@implementation Delegate
- (void)applicationDidFinishLaunching:(NSNotification *)note {
    // Ask once for what the engine needs; macOS shows its own prompts.
    if (!CGPreflightListenEventAccess()) CGRequestListenEventAccess();
    if (!CGPreflightPostEventAccess()) CGRequestPostEventAccess();
    if (!CGPreflightScreenCaptureAccess()) CGRequestScreenCaptureAccess();
    NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt: @YES};
    AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);
    // A self-contained app (DMG, Homebrew) carries its own launch.sh;
    // an app built by macos/install.sh runs the one in ~/.config/fountaindive.
    NSString *script = [[NSBundle mainBundle] pathForResource:@"launch" ofType:@"sh"];
    if (!script) script = [NSHomeDirectory() stringByAppendingPathComponent:@".config/fountaindive/launch.sh"];
    char *argv[] = {"/bin/bash", (char *)script.fileSystemRepresentation, NULL};
    posix_spawnattr_t attr; posix_spawnattr_init(&attr);
    posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETPGROUP); posix_spawnattr_setpgroup(&attr, 0);
    if (posix_spawn(&child, "/bin/bash", NULL, &attr, argv, environ) != 0) { [NSApp terminate:nil]; return; }
    dispatch_async(dispatch_get_global_queue(0, 0), ^{
        int status; waitpid(child, &status, 0); child = 0;
        dispatch_async(dispatch_get_main_queue(), ^{ [NSApp terminate:nil]; });
    });
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)app {
    if (child > 0) { kill(-child, SIGTERM); }
    return NSTerminateNow;
}
- (BOOL)applicationShouldHandleReopen:(NSApplication *)app hasVisibleWindows:(BOOL)flag { return NO; }
@end

int main(void) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        Delegate *d = [Delegate new];
        app.delegate = d;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app run];
    }
    return 0;
}
