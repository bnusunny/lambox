/*
 * bpf-fence: probe tool for the privileged image. Loads cgroup/connect4 and cgroup/connect6
 * programs that refuse connections to the metadata service (169.254.169.254, and its
 * IPv4-mapped IPv6 form) from processes in one cgroup, with raw bpf(2) calls and hand-assembled
 * instructions: the guest kernel has no BTF and no JIT, and the image has no clang.
 *
 *   bpf-fence attach DIR   load both programs and attach them to the cgroup DIR
 *   bpf-fence query DIR    print the ids of the programs attached to DIR
 *   bpf-fence detach DIR   detach every connect4 and connect6 program from DIR
 *   bpf-fence uidtest      load (not attach) a connect4 program that calls
 *                          bpf_get_current_uid_gid, to learn whether the helper is allowed
 *
 * Compiled in the image build (variants/priv/Dockerfile). Never shipped.
 */
#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

/* 169.254.169.254 as user_ip4 holds it (network order), read as a little-endian u32. */
#define MD_IP4 ((int32_t)0xfea9fea9)
/* The third word of ::ffff:0:0/96 (bytes 00 00 ff ff), read the same way. */
#define MAPPED ((int32_t)0xffff0000)

#define INSN(c, d, s, o, i) ((struct bpf_insn){.code = (c), .dst_reg = (d), .src_reg = (s), .off = (o), .imm = (i)})
#define LDX_W(d, s, o) INSN(BPF_LDX | BPF_MEM | BPF_W, d, s, o, 0)
#define MOV_K(d, i) INSN(BPF_ALU64 | BPF_MOV | BPF_K, d, 0, 0, i)
#define JNE32_K(d, i, o) INSN(BPF_JMP32 | BPF_JNE | BPF_K, d, 0, o, i)
#define JEQ32_K(d, i, o) INSN(BPF_JMP32 | BPF_JEQ | BPF_K, d, 0, o, i)
#define CALL(f) INSN(BPF_JMP | BPF_CALL, 0, 0, 0, f)
#define EXIT() INSN(BPF_JMP | BPF_EXIT, 0, 0, 0, 0)

/* r1 is struct bpf_sock_addr: user_ip4 at 4, user_ip6[4] at 8..24. Return 1 allows, 0 refuses. */
static const struct bpf_insn connect4[] = {
    LDX_W(2, 1, 4),         /* r2 = user_ip4 */
    MOV_K(0, 1),            /* allow */
    JNE32_K(2, MD_IP4, 1),  /* not the metadata address: keep allow */
    MOV_K(0, 0),            /* refuse */
    EXIT(),
};

static const struct bpf_insn connect6[] = {
    LDX_W(2, 1, 20),        /* r2 = user_ip6[3] */
    LDX_W(3, 1, 16),        /* r3 = user_ip6[2] */
    MOV_K(0, 1),
    JNE32_K(2, MD_IP4, 2),
    JNE32_K(3, MAPPED, 1),
    MOV_K(0, 0),
    EXIT(),
};

static const struct bpf_insn uid_prog[] = {
    CALL(BPF_FUNC_get_current_uid_gid),
    JEQ32_K(0, 0, 2),       /* uid 0: allow */
    MOV_K(0, 0),
    EXIT(),
    MOV_K(0, 1),
    EXIT(),
};

static char log_buf[65536];

static long bpf(int cmd, union bpf_attr *attr) {
    return syscall(__NR_bpf, cmd, attr, sizeof(*attr));
}

static int load(const struct bpf_insn *insns, size_t count, enum bpf_attach_type type, const char *name) {
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.prog_type = BPF_PROG_TYPE_CGROUP_SOCK_ADDR;
    attr.expected_attach_type = type;
    attr.insns = (uint64_t)(uintptr_t)insns;
    attr.insn_cnt = (uint32_t)count;
    attr.license = (uint64_t)(uintptr_t)"GPL";
    attr.log_buf = (uint64_t)(uintptr_t)log_buf;
    attr.log_size = sizeof(log_buf);
    attr.log_level = 1;
    strncpy(attr.prog_name, name, sizeof(attr.prog_name) - 1);
    log_buf[0] = 0;
    int fd = (int)bpf(BPF_PROG_LOAD, &attr);
    if (fd < 0) {
        fprintf(stderr, "load %s: %s\n%s\n", name, strerror(errno), log_buf);
    }
    return fd;
}

static int prog_id(int fd) {
    struct bpf_prog_info info;
    union bpf_attr attr;
    memset(&info, 0, sizeof(info));
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = (uint32_t)fd;
    attr.info.info_len = sizeof(info);
    attr.info.info = (uint64_t)(uintptr_t)&info;
    return bpf(BPF_OBJ_GET_INFO_BY_FD, &attr) == 0 ? (int)info.id : -1;
}

static int attach(int cgroup, int prog, enum bpf_attach_type type) {
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.target_fd = (uint32_t)cgroup;
    attr.attach_bpf_fd = (uint32_t)prog;
    attr.attach_type = type;
    attr.attach_flags = BPF_F_ALLOW_MULTI;
    if (bpf(BPF_PROG_ATTACH, &attr) != 0) {
        fprintf(stderr, "attach type %d: %s\n", type, strerror(errno));
        return -1;
    }
    return 0;
}

static int query(int cgroup, enum bpf_attach_type type, uint32_t *ids, uint32_t max) {
    union bpf_attr attr;
    memset(&attr, 0, sizeof(attr));
    attr.query.target_fd = (uint32_t)cgroup;
    attr.query.attach_type = type;
    attr.query.prog_ids = (uint64_t)(uintptr_t)ids;
    attr.query.prog_cnt = max;
    if (bpf(BPF_PROG_QUERY, &attr) != 0) {
        fprintf(stderr, "query type %d: %s\n", type, strerror(errno));
        return -1;
    }
    return (int)attr.query.prog_cnt;
}

static int detach_all(int cgroup, enum bpf_attach_type type) {
    uint32_t ids[64];
    int n = query(cgroup, type, ids, 64);
    int failed = n < 0;
    for (int i = 0; i < n; i++) {
        union bpf_attr attr;
        memset(&attr, 0, sizeof(attr));
        attr.prog_id = ids[i];
        int fd = (int)bpf(BPF_PROG_GET_FD_BY_ID, &attr);
        if (fd < 0) {
            fprintf(stderr, "get fd of prog %u: %s\n", ids[i], strerror(errno));
            failed = 1;
            continue;
        }
        memset(&attr, 0, sizeof(attr));
        attr.target_fd = (uint32_t)cgroup;
        attr.attach_bpf_fd = (uint32_t)fd;
        attr.attach_type = type;
        if (bpf(BPF_PROG_DETACH, &attr) != 0) {
            fprintf(stderr, "detach prog %u: %s\n", ids[i], strerror(errno));
            failed = 1;
        } else {
            printf("detached prog %u (type %d)\n", ids[i], type);
        }
        close(fd);
    }
    return failed;
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "uidtest") == 0) {
        int fd = load(uid_prog, sizeof(uid_prog) / sizeof(uid_prog[0]), BPF_CGROUP_INET4_CONNECT, "lambox_uid");
        printf("uid helper in cgroup/connect4: %s\n", fd >= 0 ? "allowed" : "refused");
        return fd >= 0 ? 0 : 1;
    }
    if (argc != 3) {
        fprintf(stderr, "usage: bpf-fence attach|query|detach CGROUP_DIR | bpf-fence uidtest\n");
        return 2;
    }
    int cgroup = open(argv[2], O_RDONLY | O_DIRECTORY);
    if (cgroup < 0) {
        fprintf(stderr, "open %s: %s\n", argv[2], strerror(errno));
        return 1;
    }
    if (strcmp(argv[1], "attach") == 0) {
        int p4 = load(connect4, sizeof(connect4) / sizeof(connect4[0]), BPF_CGROUP_INET4_CONNECT, "lambox_md4");
        int p6 = load(connect6, sizeof(connect6) / sizeof(connect6[0]), BPF_CGROUP_INET6_CONNECT, "lambox_md6");
        if (p4 < 0 || p6 < 0) return 1;
        if (attach(cgroup, p4, BPF_CGROUP_INET4_CONNECT) || attach(cgroup, p6, BPF_CGROUP_INET6_CONNECT)) return 1;
        /* The cgroup holds the programs now; they stay attached after this process exits. */
        printf("attached connect4 prog %d and connect6 prog %d to %s\n", prog_id(p4), prog_id(p6), argv[2]);
        return 0;
    }
    if (strcmp(argv[1], "query") == 0) {
        uint32_t ids[64];
        int n4 = query(cgroup, BPF_CGROUP_INET4_CONNECT, ids, 64);
        printf("connect4 programs: %d\n", n4);
        int n6 = query(cgroup, BPF_CGROUP_INET6_CONNECT, ids, 64);
        printf("connect6 programs: %d\n", n6);
        return n4 < 0 || n6 < 0;
    }
    if (strcmp(argv[1], "detach") == 0) {
        return detach_all(cgroup, BPF_CGROUP_INET4_CONNECT) | detach_all(cgroup, BPF_CGROUP_INET6_CONNECT);
    }
    fprintf(stderr, "unknown command %s\n", argv[1]);
    return 2;
}
