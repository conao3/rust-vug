import Leanassay
import LeanRustGen.Embed.vug.hdb88086f275b4e9b.model

#assay model.classify using
  model.classify_record_iff model.classify_nonrecord model.classify_packages_path
  model.classify_plain_repository model.classify_append_swap
#assay model.decideMerge using
  model.decideMerge_auto_iff model.decideMerge_reject_iff model.decideMerge_incomplete_iff
  model.decideMerge_append_swap
#assay model.originMatches using
  model.originMatches_iff model.originMatches_append
