/* Dummy credentials only. Both builds use the default creating-app ACL. */
#include <Security/Security.h>
#include <stdio.h>
#include <string.h>

#ifndef BUILD_VARIANT
#define BUILD_VARIANT 1
#endif

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    printf("Signing fixture build %d\n", BUILD_VARIANT);
    OSStatus status = SecKeychainSetUserInteractionAllowed(false);
    if (status != errSecSuccess) return 3;
    const char *service = argv[2];
    const char *account = "local-signing-test";
    const char *dummy = "dummy-spotifast-signing-credential";
    SecKeychainItemRef item = NULL;
    if (strcmp(argv[1], "create") == 0) {
        status = SecKeychainAddGenericPassword(NULL, (UInt32)strlen(service), service,
            (UInt32)strlen(account), account, (UInt32)strlen(dummy), dummy, &item);
    } else {
        UInt32 length = 0;
        void *password = NULL;
        status = SecKeychainFindGenericPassword(NULL, (UInt32)strlen(service), service,
            (UInt32)strlen(account), account, &length, &password, &item);
        if (status == errSecItemNotFound && strcmp(argv[1], "delete") == 0) return 0;
        if (status == errSecSuccess) {
            if (strcmp(argv[1], "delete") == 0) {
                status = SecKeychainItemDelete(item);
            } else if (strcmp(argv[1], "read") != 0 || length != strlen(dummy) ||
                       memcmp(password, dummy, length) != 0) {
                status = errSecParam;
            }
            SecKeychainItemFreeContent(NULL, password);
        }
    }
    if (item) CFRelease(item);
    if (status != errSecSuccess) {
        fprintf(stderr, "Dummy Keychain operation failed: %d\n", (int)status);
        return 1;
    }
    return 0;
}
