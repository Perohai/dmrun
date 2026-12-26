// Optional test DLL for server/tests/windows_extensions.rs, built against
// the public SDK. Each failed check returns the name of the callback.
#include <byondapi.h>
using V = CByondValue;

static V failure(const char *name) {
    V error{};
    ByondValue_SetStr(&error, name);
    return error;
}

extern "C" BYOND_EXPORT V check_callbacks(u4c argc, V *args) {
    if (argc != 6) return failure("arguments");
    V num{}, found{}, obj{}, grid{}, row{}, len{};
    if (!Byond_ReadPointer(&args[0], &num) || ByondValue_GetNum(&num) != 6)
        return failure("read_pointer");
    ByondValue_SetNum(&num, 42);
    if (!Byond_WritePointer(&args[0], &num)) return failure("write_pointer");
    if (!Byond_NewArglist(&args[1], &args[2], &obj)) return failure("new_arglist");
    if (!Byond_LocateIn(&args[1], nullptr, &found) || !ByondValue_Equals(&found, &obj))
        return failure("locate_world");
    if (!Byond_LocateIn(&args[1], &args[3], &found) || !ByondValue_IsNull(&found))
        return failure("locate_in");
    if (Byond_ListRemove(&args[3], &args[4], 2) != 2) return failure("remove");
    u4c shape[] = {2, 3};
    if (!Byond_CreateDimensionalList(&grid, shape, 2)) return failure("dimlist");
    ByondValue_SetNum(&num, 2);
    if (!Byond_ReadListIndex(&grid, &num, &row) || !Byond_Length(&row, &len)
        || ByondValue_GetNum(&len) != 3) return failure("length");
    return obj;
}
