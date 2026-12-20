#include <stdio.h>
#include <stdbool.h>
#include <unistd.h>
#include <CoreGraphics/CoreGraphics.h>
#include <IOKit/hidsystem/IOHIDLib.h>
extern bool AXIsProcessTrusted(void);
int main(void){
  printf("pid=%d ppid=%d listen=%d post=%d capture=%d hid=%d ax=%d\n", getpid(), getppid(),
    CGPreflightListenEventAccess(), CGPreflightPostEventAccess(), CGPreflightScreenCaptureAccess(),
    (int)IOHIDCheckAccess(kIOHIDRequestTypeListenEvent), AXIsProcessTrusted());
  return 0;
}
