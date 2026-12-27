#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
int wmain(int argc, wchar_t **argv) {
    if (argc != 2) return 2;
    // Use only the packaged companion DLL and system libraries, never the game CWD.
    if (!SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)) return 1;
    auto api = LoadLibraryExW(L"byondcore.dll", nullptr, LOAD_LIBRARY_SEARCH_APPLICATION_DIR);
    if (!api) return 1;
    using Host = int (*)(wchar_t const *);
    auto entry = reinterpret_cast<Host>(GetProcAddress(api, "dmrun_extension_host"));
    return entry ? entry(argv[1]) : 1;
}
#else
extern "C" int dmrun_extension_host(const char *library);
int main(int argc, char **argv) {
    return argc == 2 ? dmrun_extension_host(argv[1]) : 2;
}
#endif
