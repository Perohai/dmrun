// Optional smoke test for the Windows worker, built against the public SDK.
#include <byondapi.h>

extern "C" BYOND_EXPORT const char *echo(int argc, const char **argv) {
    return argc == 1 ? argv[0] : "";
}

extern "C" BYOND_EXPORT CByondValue count_items(u4c argc, CByondValue *args) {
    CByondValue result{};
    if (argc == 1) Byond_Length(&args[0], &result);
    return result;
}
