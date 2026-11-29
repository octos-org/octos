//! T-0765 evidence-only fixture: >150 net test lines so a draft PR
//! trips the test-line ratchet without any maintainer label. The PR is
//! closed and this file discarded after the CI run; never merge.

struct Case {
    input: &'static str,
    expected_len: usize,
}

const CASES: &[Case] = &[
    Case {
        input: "t0765-evidence-payload-000-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-001-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-002-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-003-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-004-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-005-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-006-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-007-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-008-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-009-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-010-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-011-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-012-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-013-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-014-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-015-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-016-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-017-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-018-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-019-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-020-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-021-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-022-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-023-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-024-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-025-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-026-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-027-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-028-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-029-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-030-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-031-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-032-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-033-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-034-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-035-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-036-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-037-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-038-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-039-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-040-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-041-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-042-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-043-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-044-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-045-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-046-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-047-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-048-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-049-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-050-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-051-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-052-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-053-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-054-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-055-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-056-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-057-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-058-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-059-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-060-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-061-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-062-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-063-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-064-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-065-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-066-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-067-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-068-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-069-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-070-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-071-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-072-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-073-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-074-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-075-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-076-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-077-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-078-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-079-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-080-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-081-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-082-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-083-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-084-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-085-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-086-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-087-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-088-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-089-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-090-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-091-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-092-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-093-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-094-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-095-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-096-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-097-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-098-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-099-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-100-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-101-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-102-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-103-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-104-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-105-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-106-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-107-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-108-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
    Case {
        input: "t0765-evidence-payload-109-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        expected_len: 59,
    },
];

#[test]
fn t0765_evidence_lengths_match() {
    for case in CASES {
        assert_eq!(case.input.len(), case.expected_len, "{}", case.input);
    }
}

#[test]
fn t0765_evidence_all_ascii() {
    for case in CASES {
        assert!(case.input.is_ascii(), "{}", case.input);
    }
}
