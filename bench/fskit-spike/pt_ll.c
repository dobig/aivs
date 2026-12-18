/*
 * pt_ll.c — minimal path-based passthrough filesystem on the libfuse3
 * low-level API, used to probe macFUSE 5.x's FSKit backend.
 *
 *   pt_ll <source-dir> <mountpoint> [-o backend=fskit,...] [-f] [-s]
 *
 * Inodes map to paths relative to <source-dir> (a hash table keyed by the
 * underlying st_ino). Not production code: renames of directories do not
 * re-path descendants. Every request logs fuse_req_ctx() (uid/gid/pid) to
 * stderr when PT_LOG_CTX=1, so we can see what the FSKit backend forwards.
 * Sending SIGUSR1 calls fuse_lowlevel_notify_inval_entry/inode on the root
 * and prints the return codes (probe for the notification API).
 */
#define FUSE_USE_VERSION 318
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0
#include <fuse_lowlevel.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <sys/time.h>
#include <unistd.h>

static char *g_src;
static struct fuse_session *g_se;
static int g_logctx;
static double g_timeout = 1.0;

/* ---- inode table: fuse ino == backing st_ino (root -> 1) ---- */
struct node { fuse_ino_t ino; char *path; uint64_t nlookup; struct node *next; };
#define NB 65536
static struct node *tab[NB];
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static fuse_ino_t root_real;

static struct node *find_l(fuse_ino_t ino) {
	for (struct node *n = tab[ino % NB]; n; n = n->next) if (n->ino == ino) return n;
	return NULL;
}
static char *ino_path(fuse_ino_t ino) { /* returns malloc'd full path */
	char *r = NULL;
	pthread_mutex_lock(&mu);
	if (ino == FUSE_ROOT_ID) r = strdup(g_src);
	else { struct node *n = find_l(ino); if (n) asprintf(&r, "%s/%s", g_src, n->path); }
	pthread_mutex_unlock(&mu);
	return r;
}
static char *rel_of(fuse_ino_t parent, const char *name) { /* relative child path */
	char *r = NULL;
	pthread_mutex_lock(&mu);
	if (parent == FUSE_ROOT_ID) r = strdup(name);
	else { struct node *n = find_l(parent); if (n) asprintf(&r, "%s/%s", n->path, name); }
	pthread_mutex_unlock(&mu);
	return r;
}
static fuse_ino_t map_ino(ino_t real) { return real == root_real ? FUSE_ROOT_ID : (fuse_ino_t)real; }

static void logctx(fuse_req_t req, const char *op) {
	if (!g_logctx) return;
	const struct fuse_ctx *c = fuse_req_ctx(req);
	fprintf(stderr, "[ctx] %-10s uid=%u gid=%u pid=%d umask=%o\n", op, c->uid, c->gid, c->pid, c->umask);
}

static int do_lookup(const char *rel, struct fuse_entry_param *e) {
	char *full; asprintf(&full, "%s/%s", g_src, rel);
	memset(e, 0, sizeof *e);
	int rc = lstat(full, &e->attr) ? errno : 0;
	free(full);
	if (rc) return rc;
	e->ino = map_ino(e->attr.st_ino);
	e->attr.st_ino = e->ino;
	e->attr_timeout = e->entry_timeout = g_timeout;
	pthread_mutex_lock(&mu);
	struct node *n = find_l(e->ino);
	if (!n) { n = calloc(1, sizeof *n); n->ino = e->ino; n->next = tab[e->ino % NB]; tab[e->ino % NB] = n; n->path = strdup(rel); }
	else if (strcmp(n->path, rel)) { free(n->path); n->path = strdup(rel); }
	n->nlookup++;
	pthread_mutex_unlock(&mu);
	return 0;
}

static void reply_entry_rel(fuse_req_t req, char *rel) {
	struct fuse_entry_param e;
	int rc = rel ? do_lookup(rel, &e) : ENOENT;
	free(rel);
	if (rc) fuse_reply_err(req, rc); else fuse_reply_entry(req, &e);
}

static void pt_init(void *ud, struct fuse_conn_info *conn) {
	(void)ud;
	fprintf(stderr, "[init] proto %u.%u capable=0x%llx want=0x%llx max_write=%u max_read=%u\n",
		conn->proto_major, conn->proto_minor,
		(unsigned long long)conn->capable_ext, (unsigned long long)conn->want_ext,
		conn->max_write, conn->max_read);
}

static void pt_lookup(fuse_req_t req, fuse_ino_t parent, const char *name) {
	logctx(req, "lookup");
	char *rel = rel_of(parent, name);
	if (!rel) { fuse_reply_err(req, ESTALE); return; }
	struct fuse_entry_param e;
	int rc = do_lookup(rel, &e);
	free(rel);
	if (rc == ENOENT) { memset(&e, 0, sizeof e); e.entry_timeout = g_timeout; fuse_reply_entry(req, &e); }
	else if (rc) fuse_reply_err(req, rc);
	else fuse_reply_entry(req, &e);
}

static void pt_forget(fuse_req_t req, fuse_ino_t ino, uint64_t nl) {
	pthread_mutex_lock(&mu);
	struct node *n = find_l(ino);
	if (n) n->nlookup = n->nlookup > nl ? n->nlookup - nl : 0; /* keep path entries; spike only */
	pthread_mutex_unlock(&mu);
	fuse_reply_none(req);
}

static void pt_getattr(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
	logctx(req, "getattr");
	struct stat st; int rc;
	if (fi && fi->fh) rc = fstat((int)fi->fh, &st) ? errno : 0;
	else { char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; } rc = lstat(p, &st) ? errno : 0; free(p); }
	if (rc) { fuse_reply_err(req, rc); return; }
	st.st_ino = ino;
	fuse_reply_attr(req, &st, g_timeout);
}

static void pt_setattr(fuse_req_t req, fuse_ino_t ino, struct stat *a, int to_set, struct fuse_file_info *fi) {
	logctx(req, "setattr");
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	int rc = 0;
	if (!rc && (to_set & FUSE_SET_ATTR_MODE)) rc = lchmod(p, a->st_mode) ? errno : 0;
	if (!rc && (to_set & (FUSE_SET_ATTR_UID | FUSE_SET_ATTR_GID)))
		rc = lchown(p, (to_set & FUSE_SET_ATTR_UID) ? a->st_uid : (uid_t)-1, (to_set & FUSE_SET_ATTR_GID) ? a->st_gid : (gid_t)-1) ? errno : 0;
	if (!rc && (to_set & FUSE_SET_ATTR_SIZE))
		rc = (fi && fi->fh ? ftruncate((int)fi->fh, a->st_size) : truncate(p, a->st_size)) ? errno : 0;
	if (!rc && (to_set & (FUSE_SET_ATTR_ATIME | FUSE_SET_ATTR_MTIME))) {
		struct timespec ts[2] = {{0, UTIME_OMIT}, {0, UTIME_OMIT}};
		if (to_set & FUSE_SET_ATTR_ATIME_NOW) ts[0].tv_nsec = UTIME_NOW; else if (to_set & FUSE_SET_ATTR_ATIME) ts[0] = a->st_atimespec;
		if (to_set & FUSE_SET_ATTR_MTIME_NOW) ts[1].tv_nsec = UTIME_NOW; else if (to_set & FUSE_SET_ATTR_MTIME) ts[1] = a->st_mtimespec;
		rc = utimensat(AT_FDCWD, p, ts, AT_SYMLINK_NOFOLLOW) ? errno : 0;
	}
	if (rc) { free(p); fuse_reply_err(req, rc); return; }
	struct stat st; rc = lstat(p, &st) ? errno : 0; free(p);
	if (rc) { fuse_reply_err(req, rc); return; }
	st.st_ino = ino;
	fuse_reply_attr(req, &st, g_timeout);
}

static void pt_readlink(fuse_req_t req, fuse_ino_t ino) {
	char *p = ino_path(ino); char buf[PATH_MAX + 1];
	if (!p) { fuse_reply_err(req, ESTALE); return; }
	ssize_t n = readlink(p, buf, PATH_MAX); free(p);
	if (n < 0) { fuse_reply_err(req, errno); return; }
	buf[n] = 0; fuse_reply_readlink(req, buf);
}

#define WITH_CHILD(parent, name) \
	char *rel = rel_of(parent, name); if (!rel) { fuse_reply_err(req, ESTALE); return; } \
	char *full; asprintf(&full, "%s/%s", g_src, rel);

static void pt_mknod(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode, dev_t rdev) {
	logctx(req, "mknod");
	WITH_CHILD(parent, name);
	int rc = S_ISREG(mode) ? ({ int fd = open(full, O_CREAT | O_EXCL | O_WRONLY, mode & 07777); fd < 0 ? errno : (close(fd), 0); })
	                       : (mknod(full, mode, rdev) ? errno : 0);
	free(full);
	if (rc) { free(rel); fuse_reply_err(req, rc); return; }
	reply_entry_rel(req, rel);
}
static void pt_mkdir(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode) {
	logctx(req, "mkdir");
	WITH_CHILD(parent, name);
	int rc = mkdir(full, mode) ? errno : 0; free(full);
	if (rc) { free(rel); fuse_reply_err(req, rc); return; }
	reply_entry_rel(req, rel);
}
static void pt_symlink(fuse_req_t req, const char *link, fuse_ino_t parent, const char *name) {
	logctx(req, "symlink");
	WITH_CHILD(parent, name);
	int rc = symlink(link, full) ? errno : 0; free(full);
	if (rc) { free(rel); fuse_reply_err(req, rc); return; }
	reply_entry_rel(req, rel);
}
static void pt_link(fuse_req_t req, fuse_ino_t ino, fuse_ino_t parent, const char *name) {
	logctx(req, "link");
	char *src = ino_path(ino); if (!src) { fuse_reply_err(req, ESTALE); return; }
	WITH_CHILD(parent, name);
	int rc = link(src, full) ? errno : 0; free(full); free(src);
	if (rc) { free(rel); fuse_reply_err(req, rc); return; }
	reply_entry_rel(req, rel);
}
static void pt_unlink(fuse_req_t req, fuse_ino_t parent, const char *name) {
	logctx(req, "unlink");
	WITH_CHILD(parent, name);
	int rc = unlink(full) ? errno : 0; free(full); free(rel); fuse_reply_err(req, rc);
}
static void pt_rmdir(fuse_req_t req, fuse_ino_t parent, const char *name) {
	logctx(req, "rmdir");
	WITH_CHILD(parent, name);
	int rc = rmdir(full) ? errno : 0; free(full); free(rel); fuse_reply_err(req, rc);
}
static void pt_rename(fuse_req_t req, fuse_ino_t parent, const char *name, fuse_ino_t np, const char *nn, unsigned int flags) {
	logctx(req, "rename");
	char *a = rel_of(parent, name), *b = rel_of(np, nn);
	if (!a || !b) { free(a); free(b); fuse_reply_err(req, ESTALE); return; }
	char *fa, *fb; asprintf(&fa, "%s/%s", g_src, a); asprintf(&fb, "%s/%s", g_src, b);
	if (flags) fprintf(stderr, "[rename] flags=0x%x\n", flags);
	int rc = renamex_np(fa, fb, flags) ? errno : 0;
	if (!rc) { /* update path of the moved node */
		struct stat st;
		if (!lstat(fb, &st)) {
			pthread_mutex_lock(&mu);
			struct node *n = find_l(map_ino(st.st_ino));
			if (n) { free(n->path); n->path = strdup(b); }
			pthread_mutex_unlock(&mu);
		}
	}
	free(fa); free(fb); free(a); free(b);
	fuse_reply_err(req, rc);
}

static void pt_open(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
	logctx(req, "open");
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	int fd = open(p, fi->flags & ~O_NOFOLLOW); free(p);
	if (fd < 0) { fuse_reply_err(req, errno); return; }
	fi->fh = fd; fi->keep_cache = 1;
	fuse_reply_open(req, fi);
}
static void pt_create(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode, struct fuse_file_info *fi) {
	logctx(req, "create");
	WITH_CHILD(parent, name);
	int fd = open(full, (fi->flags | O_CREAT) & ~O_NOFOLLOW, mode); free(full);
	if (fd < 0) { free(rel); fuse_reply_err(req, errno); return; }
	struct fuse_entry_param e; int rc = do_lookup(rel, &e); free(rel);
	if (rc) { close(fd); fuse_reply_err(req, rc); return; }
	fi->fh = fd;
	fuse_reply_create(req, &e, fi);
}
static void pt_read(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi) {
	(void)ino;
	struct fuse_bufvec buf = FUSE_BUFVEC_INIT(size);
	buf.buf[0].flags = FUSE_BUF_IS_FD | FUSE_BUF_FD_SEEK;
	buf.buf[0].fd = (int)fi->fh; buf.buf[0].pos = off;
	fuse_reply_data(req, &buf, FUSE_BUF_SPLICE_MOVE);
}
static void pt_write_buf(fuse_req_t req, fuse_ino_t ino, struct fuse_bufvec *in, off_t off, struct fuse_file_info *fi) {
	(void)ino;
	struct fuse_bufvec out = FUSE_BUFVEC_INIT(fuse_buf_size(in));
	out.buf[0].flags = FUSE_BUF_IS_FD | FUSE_BUF_FD_SEEK;
	out.buf[0].fd = (int)fi->fh; out.buf[0].pos = off;
	ssize_t n = fuse_buf_copy(&out, in, 0);
	if (n < 0) fuse_reply_err(req, (int)-n); else fuse_reply_write(req, (size_t)n);
}
static void pt_flush(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) { (void)ino; (void)fi; fuse_reply_err(req, 0); }
static void pt_release(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) { (void)ino; close((int)fi->fh); fuse_reply_err(req, 0); }
static void pt_fsync(fuse_req_t req, fuse_ino_t ino, int ds, struct fuse_file_info *fi) { (void)ino; (void)ds; fuse_reply_err(req, fsync((int)fi->fh) ? errno : 0); }

struct dh { DIR *d; };
static void pt_opendir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
	logctx(req, "opendir");
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	DIR *d = opendir(p); free(p);
	if (!d) { fuse_reply_err(req, errno); return; }
	struct dh *h = calloc(1, sizeof *h); h->d = d; fi->fh = (uint64_t)(uintptr_t)h;
	fuse_reply_open(req, fi);
}
static void pt_readdir(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi) {
	(void)ino;
	struct dh *h = (struct dh *)(uintptr_t)fi->fh;
	char *buf = calloc(1, size); size_t used = 0;
	seekdir(h->d, off);
	struct dirent *de;
	while ((de = readdir(h->d))) {
		struct stat st = {0}; st.st_ino = map_ino(de->d_ino); st.st_mode = DTTOIF(de->d_type);
		off_t next = telldir(h->d);
		size_t n = fuse_add_direntry(req, buf + used, size - used, de->d_name, &st, next);
		if (n > size - used) break;
		used += n;
	}
	fuse_reply_buf(req, buf, used); free(buf);
}
static void pt_releasedir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi) {
	(void)ino; struct dh *h = (struct dh *)(uintptr_t)fi->fh; closedir(h->d); free(h); fuse_reply_err(req, 0);
}
static void pt_statfs(fuse_req_t req, fuse_ino_t ino) {
	(void)ino; struct statvfs s; if (statvfs(g_src, &s)) fuse_reply_err(req, errno); else fuse_reply_statfs(req, &s);
}
static void pt_setxattr(fuse_req_t req, fuse_ino_t ino, const char *name, const char *value, size_t size, int flags) {
	logctx(req, "setxattr");
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	int rc = setxattr(p, name, value, size, 0, flags | XATTR_NOFOLLOW) ? errno : 0; free(p); fuse_reply_err(req, rc);
}
static void pt_getxattr(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size) {
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	char *buf = size ? malloc(size) : NULL;
	ssize_t n = getxattr(p, name, buf, size, 0, XATTR_NOFOLLOW); free(p);
	if (n < 0) fuse_reply_err(req, errno);
	else if (!size) fuse_reply_xattr(req, (size_t)n);
	else fuse_reply_buf(req, buf, (size_t)n);
	free(buf);
}
static void pt_listxattr(fuse_req_t req, fuse_ino_t ino, size_t size) {
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	char *buf = size ? malloc(size) : NULL;
	ssize_t n = listxattr(p, buf, size, XATTR_NOFOLLOW); free(p);
	if (n < 0) fuse_reply_err(req, errno);
	else if (!size) fuse_reply_xattr(req, (size_t)n);
	else fuse_reply_buf(req, buf, (size_t)n);
	free(buf);
}
static void pt_removexattr(fuse_req_t req, fuse_ino_t ino, const char *name) {
	char *p = ino_path(ino); if (!p) { fuse_reply_err(req, ESTALE); return; }
	int rc = removexattr(p, name, XATTR_NOFOLLOW) ? errno : 0; free(p); fuse_reply_err(req, rc);
}

static const struct fuse_lowlevel_ops ops = {
	.init = pt_init, .lookup = pt_lookup, .forget = pt_forget, .getattr = pt_getattr,
	.setattr = pt_setattr, .readlink = pt_readlink, .mknod = pt_mknod, .mkdir = pt_mkdir,
	.symlink = pt_symlink, .link = pt_link, .unlink = pt_unlink, .rmdir = pt_rmdir,
	.rename = pt_rename, .open = pt_open, .create = pt_create, .read = pt_read,
	.write_buf = pt_write_buf, .flush = pt_flush, .release = pt_release, .fsync = pt_fsync,
	.opendir = pt_opendir, .readdir = pt_readdir, .releasedir = pt_releasedir,
	.statfs = pt_statfs, .setxattr = pt_setxattr, .getxattr = pt_getxattr,
	.listxattr = pt_listxattr, .removexattr = pt_removexattr,
};

static void *notify_probe(void *arg) {
	(void)arg;
	sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR1);
	for (;;) {
		int sig; sigwait(&s, &sig);
		int a = fuse_lowlevel_notify_inval_entry(g_se, FUSE_ROOT_ID, "probe", 5);
		int b = fuse_lowlevel_notify_inval_inode(g_se, FUSE_ROOT_ID, 0, 0);
		int c = fuse_lowlevel_notify_delete(g_se, FUSE_ROOT_ID, 2, "probe", 5);
		fprintf(stderr, "[notify] inval_entry=%d inval_inode=%d delete=%d (%s)\n", a, b, c, strerror(a < 0 ? -a : 0));
	}
	return NULL;
}

int main(int argc, char **argv) {
	if (argc < 3) { fprintf(stderr, "usage: %s SRC MNT [fuse opts]\n", argv[0]); return 2; }
	g_src = realpath(argv[1], NULL);
	if (!g_src) { perror(argv[1]); return 1; }
	struct stat rs; stat(g_src, &rs); root_real = rs.st_ino;
	g_logctx = getenv("PT_LOG_CTX") && atoi(getenv("PT_LOG_CTX"));
	if (getenv("PT_TIMEOUT")) g_timeout = atof(getenv("PT_TIMEOUT"));
	const char *mnt = argv[2];
	/* fuse args = argv[0] + argv[3..] */
	struct fuse_args args = FUSE_ARGS_INIT(0, NULL);
	fuse_opt_add_arg(&args, argv[0]);
	int single = 0;
	for (int i = 3; i < argc; i++) { if (!strcmp(argv[i], "-s")) single = 1; else fuse_opt_add_arg(&args, argv[i]); }

	sigset_t s; sigemptyset(&s); sigaddset(&s, SIGUSR1); pthread_sigmask(SIG_BLOCK, &s, NULL);

	g_se = fuse_session_new(&args, &ops, sizeof ops, NULL);
	if (!g_se) { fprintf(stderr, "fuse_session_new failed\n"); return 1; }
	if (fuse_set_signal_handlers(g_se)) return 1;
	int rc = fuse_session_mount(g_se, mnt);
	fprintf(stderr, "[main] fuse_session_mount(%s) = %d, fd=%d\n", mnt, rc, fuse_session_fd(g_se));
	if (rc) { fuse_session_destroy(g_se); return 1; }
	pthread_t t; pthread_create(&t, NULL, notify_probe, NULL);
	if (single) rc = fuse_session_loop(g_se);
	else { struct fuse_loop_config *cfg = fuse_loop_cfg_create(); fuse_loop_cfg_set_max_threads(cfg, 16); rc = fuse_session_loop_mt(g_se, cfg); fuse_loop_cfg_destroy(cfg); }
	fprintf(stderr, "[main] loop exited rc=%d\n", rc);
	fuse_session_unmount(g_se);
	fuse_remove_signal_handlers(g_se);
	fuse_session_destroy(g_se);
	fuse_opt_free_args(&args);
	return rc ? 1 : 0;
}
