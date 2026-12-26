# Script-test targets that live outside the Makefile (included from it; the
# Makefile is past the 1000-line split bound). Annotated and phony like every
# target (the Makefile's ANNOTATED reads mk/*.mk beside it); a member of test-scripts,
# listed on the Makefile's test-scripts line.

## test-ci-tool-scripts: Unit-test the ELF alignment check, the CI timings report, the loadtest environment model, the mutation lane's judge, the pre-merge test filter, the dev-tools table reader and drift scan and the sonic cache sync
test-ci-tool-scripts:
	$(PYTHON) $(CURDIR)/scripts/tests/test_check_elf_alignment.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_ci_timings_report.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_loadtest_env.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_mutation_lane.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_premerge_test_filter.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_dev_tools.py
	bash $(CURDIR)/scripts/tests/test_sonic_cache_sync.sh
