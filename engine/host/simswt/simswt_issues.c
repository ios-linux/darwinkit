// x86Sim: the call stacks of XCTest issues, for `x86sim test` (cli/libexec/xctest.py). XCTest records each issue with
// the call stack it captured (XCTIssue.sourceCodeContext.callStack); on a Mac, Xcode symbolicates it with
// CoreSymbolication and shows the frames in the test's own images ("Source Code Reference": function, file:line). A
// test that fails by throwing ("failed: caught error: ...") is recorded with the stack captured where the error was
// thrown (libXCTestSwiftSupport's swift_willThrow hook) and no location; Xcode reports the throwing line of the test
// method (XCTestDemoTests.swift:35), which XCTest here cannot find ("<unknown>:0" in the log). With
// X86SIM_SWT_ISSUES=<file> (set by xctest.py), -[XCTestCase recordIssue:] first writes each issue as one JSON line,
// {"test": "-[Class test]", "time" (Unix), "message": ..., "error": {"domain", "code"} (a thrown error's), "file", "line" (when
// located), "frames": [["<image path>", <offset>,
// <address>], ...]}; xctest.py symbolicates the frames on Linux (llvm-symbolizer + the test bundle's debug info),
// locates an issue without a location at the first frame in the test bundle, and keeps the frames as its call stack.
// Expected failures (XCTExpectFailure): XCTest's log names only the file (no directory), so the observation center's
// -_testCase:didRecordExpectedFailure: also writes each one, {"test", "expected": true, "reason": its failure reason
// (null without one), "message", "file", "line" (when located), "frames"}.
#include <dlfcn.h>
#include <fcntl.h>
#include <mach-o/dyld.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>

static const char* iss_path;
static IMP iss_orig, iss_exp_orig;
static pthread_mutex_t iss_mu = PTHREAD_MUTEX_INITIALIZER;

static id iss_msg(id o, const char* sel)
{
	return o ? ((id (*)(id, SEL)) objc_msgSend)(o, sel_registerName(sel)) : NULL;
}

static const char* iss_cstr(id s)
{
	return s ? ((const char* (*)(id, SEL)) objc_msgSend)(s, sel_registerName("UTF8String")) : NULL;
}

static void iss_str(FILE* f, const char* s)
{
	fputc('"', f);
	for (; s && *s; s++) {
		unsigned char c = (unsigned char) *s;
		if (c == '"' || c == '\\') fprintf(f, "\\%c", c);
		else if (c < 0x20) fprintf(f, "\\u%04x", c);
		else fputc(c, f);
	}
	fputc('"', f);
}

static void iss_write(id self, id issue, id expected)
{
	id ctx = iss_msg(issue, "sourceCodeContext");
	id loc = iss_msg(ctx, "location");
	id stack = iss_msg(ctx, "callStack");
	unsigned long n = stack ? ((unsigned long (*)(id, SEL)) objc_msgSend)(stack, sel_registerName("count")) : 0;
	if (!n && !expected)
		return;
	pthread_mutex_lock(&iss_mu);
	FILE* f = fopen(iss_path, "a");
	if (f) {
		struct timeval tv;
		gettimeofday(&tv, NULL);
		fputs("{\"test\":", f);
		iss_str(f, iss_cstr(iss_msg(self, "name")));
		fprintf(f, ",\"time\":%ld.%06ld", (long) tv.tv_sec, (long) tv.tv_usec);   // (when it was recorded)
		// XCTIssue.type (XCTIssueType: assertion failure, thrown error, uncaught exception, ...), which names the
		// issue's kind in Xcode's report
		if (class_respondsToSelector(object_getClass(issue), sel_registerName("type")))
			fprintf(f, ",\"type\":%ld", ((long (*)(id, SEL)) objc_msgSend)(issue, sel_registerName("type")));
		fputs(",\"message\":", f);
		iss_str(f, iss_cstr(iss_msg(issue, "compactDescription")));
		// the error a thrown failure carries (XCTIssue.associatedError): Xcode keeps its domain and code
		id err = class_respondsToSelector(object_getClass(issue), sel_registerName("associatedError"))
		         ? iss_msg(issue, "associatedError") : NULL;
		if (err) {
			fputs(",\"error\":{\"domain\":", f);
			iss_str(f, iss_cstr(iss_msg(err, "domain")));
			fprintf(f, ",\"code\":%ld}", ((long (*)(id, SEL)) objc_msgSend)(err, sel_registerName("code")));
		}
		if (expected) {
			const char* why = iss_cstr(iss_msg(expected, "failureReason"));
			fputs(",\"expected\":true,\"reason\":", f);
			if (why) iss_str(f, why); else fputs("null", f);
		}
		if (loc) {
			fputs(",\"file\":", f);
			iss_str(f, iss_cstr(iss_msg(iss_msg(loc, "fileURL"), "path")));
			fprintf(f, ",\"line\":%ld", ((long (*)(id, SEL)) objc_msgSend)(loc, sel_registerName("lineNumber")));
		}
		fputs(",\"frames\":[", f);
		SEL at = sel_registerName("objectAtIndex:"), addr = sel_registerName("address");
		for (unsigned long i = 0; i < n && i < 256; i++) {
			id fr = ((id (*)(id, SEL, unsigned long)) objc_msgSend)(stack, at, i);
			uint64_t a = fr && class_respondsToSelector(object_getClass(fr), addr)
			             ? ((uint64_t (*)(id, SEL)) objc_msgSend)(fr, addr) : 0;
			Dl_info info;
			if (i) fputc(',', f);
			if (a && dladdr((const void*) (uintptr_t) a, &info) && info.dli_fname) {
				fputc('[', f);
				iss_str(f, info.dli_fname);
				fprintf(f, ",%llu,%llu]", (unsigned long long) (a - (uint64_t) (uintptr_t) info.dli_fbase),
				        (unsigned long long) a);
			} else
				fprintf(f, "[null,%llu,%llu]", (unsigned long long) a, (unsigned long long) a);
		}
		fputs("]}\n", f);
		fclose(f);
	}
	pthread_mutex_unlock(&iss_mu);
}

static void iss_record(id self, SEL sel, id issue)
{
	iss_write(self, issue, NULL);
	((void (*)(id, SEL, id)) iss_orig)(self, sel, issue);
}

// -[XCTestObservationCenter _testCase:didRecordExpectedFailure:] (XCTExpectedFailure: failureReason, issue)
static void iss_expected(id self, SEL sel, id test, id expected)
{
	if (test && expected)
		iss_write(test, iss_msg(expected, "issue"), expected);
	((void (*)(id, SEL, id, id)) iss_exp_orig)(self, sel, test, expected);
}

static void iss_added(const struct mach_header* mh, intptr_t slide)
{
	if (!iss_orig) {
		Class c = objc_getClass("XCTestCase");
		Method m = c ? class_getInstanceMethod(c, sel_registerName("recordIssue:")) : NULL;
		if (m)
			iss_orig = method_setImplementation(m, (IMP) iss_record);
	}
	if (!iss_exp_orig) {
		Class c = objc_getClass("XCTestObservationCenter");
		Method m = c ? class_getInstanceMethod(c, sel_registerName("_testCase:didRecordExpectedFailure:")) : NULL;
		if (m)
			iss_exp_orig = method_setImplementation(m, (IMP) iss_expected);
	}
}

__attribute__((constructor)) static void iss_init(void)
{
	const char* p = getenv("X86SIM_SWT_ISSUES");
	if (!p || !*p)
		return;
	iss_path = strdup(p);
	_dyld_register_func_for_add_image(iss_added);
}
