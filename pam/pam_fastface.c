/*
 * pam_fastface.c - Ultra-low-latency native C PAM module for fastface-daemon.
 *
 * Connects to /run/fastface/auth.sock (< 0.1 ms overhead), sends "<user>\t<service>\n",
 * and returns PAM_SUCCESS on "OK\n" or PAM_IGNORE on any failure/timeout/daemon-down
 * so PAM always falls through cleanly to fingerprint / password.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <security/pam_appl.h>
#include <security/pam_ext.h>
#include <security/pam_modules.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <syslog.h>
#include <unistd.h>

#define DEFAULT_SOCK_PATH "/run/fastface/auth.sock"
#define DEFAULT_HARD_TIMEOUT_SEC 25

static int is_remote_service(const char *svc) {
    if (!svc || !*svc)
        return 0;
    static const char *const blocked[] = {
        "sshd",
        "cockpit",
        "cups",
        "remote",
        "ppp",
        "crond",
        "atd",
        "vsftpd",
        "proftpd",
        "xrdp-sesman",
        "rlogin",
        "rsh",
        "rexec",
        NULL
    };
    for (int i = 0; blocked[i] != NULL; i++) {
        if (strcmp(svc, blocked[i]) == 0)
            return 1;
    }
    return 0;
}

static int is_ssh_session(pam_handle_t *pamh) {
    const char *env_vars[] = {"SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", NULL};
    for (int i = 0; env_vars[i] != NULL; i++) {
        const char *v = getenv(env_vars[i]);
        if (v && *v)
            return 1;
        v = pam_getenv(pamh, env_vars[i]);
        if (v && *v)
            return 1;
    }
    return 0;
}

static void send_pam_info(pam_handle_t *pamh, const char *msg) {
    const struct pam_conv *conv = NULL;
    if (pam_get_item(pamh, PAM_CONV, (const void **)&conv) != PAM_SUCCESS || !conv || !conv->conv)
        return;
    struct pam_message pm;
    pm.msg_style = PAM_TEXT_INFO;
    pm.msg = msg;
    const struct pam_message *pmp = &pm;
    struct pam_response *resp = NULL;
    conv->conv(1, &pmp, &resp, conv->appdata_ptr);
    if (resp) {
        if (resp->resp)
            free(resp->resp);
        free(resp);
    }
}

PAM_EXTERN int pam_sm_authenticate(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    const char *sock_path = DEFAULT_SOCK_PATH;
    int hard_timeout_sec = DEFAULT_HARD_TIMEOUT_SEC;
    int quiet = (flags & PAM_SILENT) ? 1 : 0;
    int show_notice = 0;

    for (int i = 0; i < argc; i++) {
        if (strncmp(argv[i], "socket=", 7) == 0) {
            sock_path = argv[i] + 7;
        } else if (strncmp(argv[i], "timeout=", 8) == 0) {
            int t = atoi(argv[i] + 8);
            if (t >= 1 && t <= 30)
                hard_timeout_sec = t;
        } else if (strcmp(argv[i], "quiet") == 0) {
            quiet = 1;
        } else if (strcmp(argv[i], "notice") == 0) {
            show_notice = 1;
        }
    }

    const char *service = NULL;
    pam_get_item(pamh, PAM_SERVICE, (const void **)&service);
    if (is_remote_service(service))
        return PAM_IGNORE;

    const char *rhost = NULL;
    pam_get_item(pamh, PAM_RHOST, (const void **)&rhost);
    if (rhost && *rhost && strcmp(rhost, "localhost") != 0 && strcmp(rhost, "127.0.0.1") != 0 && strcmp(rhost, "::1") != 0)
        return PAM_IGNORE;

    if (is_ssh_session(pamh))
        return PAM_IGNORE;

    const char *username = NULL;
    if (pam_get_user(pamh, &username, NULL) != PAM_SUCCESS || !username || !*username)
        return PAM_IGNORE;

    /* Reject malformed usernames */
    if (strlen(username) > 128 || strchr(username, '\n') || strchr(username, '\t') || strchr(username, '/'))
        return PAM_IGNORE;

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return PAM_IGNORE;

    struct timeval tv;
    tv.tv_sec = hard_timeout_sec;
    tv.tv_usec = 0;
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    tv.tv_sec = 2;
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(sock_path) >= sizeof(addr.sun_path)) {
        close(fd);
        return PAM_IGNORE;
    }
    strcpy(addr.sun_path, sock_path);

    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        /* Daemon not running or unreachable: fall through cleanly immediately */
        close(fd);
        return PAM_IGNORE;
    }

    if (show_notice && !quiet) {
        send_pam_info(pamh, "Identifying face...");
    }

    char req[256];
    int req_len = snprintf(req, sizeof(req), "%s\t%s\n", username, service ? service : "unknown");
    if (req_len <= 0 || req_len >= (int)sizeof(req)) {
        close(fd);
        return PAM_IGNORE;
    }

    ssize_t sent = 0;
    while (sent < req_len) {
        ssize_t n = send(fd, req + sent, (size_t)(req_len - sent), MSG_NOSIGNAL);
        if (n <= 0) {
            close(fd);
            return PAM_IGNORE;
        }
        sent += n;
    }

    char resp[128];
    size_t rpos = 0;
    while (rpos < sizeof(resp) - 1) {
        ssize_t n = recv(fd, resp + rpos, sizeof(resp) - 1 - rpos, 0);
        if (n <= 0) {
            /* Interrupted (Ctrl+C / GDM cancel), timeout, or EOF: abort immediately */
            break;
        }
        rpos += (size_t)n;
        if (memchr(resp, '\n', rpos) != NULL)
            break;
    }
    resp[rpos] = '\0';
    close(fd);

    if (strncmp(resp, "OK", 2) == 0 && (resp[2] == '\n' || resp[2] == '\0')) {
        return PAM_SUCCESS;
    }

    /* Fall through to fingerprint / password */
    return PAM_IGNORE;
}

PAM_EXTERN int pam_sm_setcred(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_IGNORE;
}

PAM_EXTERN int pam_sm_acct_mgmt(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_IGNORE;
}

PAM_EXTERN int pam_sm_open_session(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_IGNORE;
}

PAM_EXTERN int pam_sm_close_session(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_IGNORE;
}

PAM_EXTERN int pam_sm_chauthtok(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    (void)pamh; (void)flags; (void)argc; (void)argv;
    return PAM_IGNORE;
}
