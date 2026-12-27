----------------------------- MODULE RustLayout -----------------------------
EXTENDS MCGeometry, TLC

Decision(value) == IF value = <<"retain">> THEN "retain" ELSE value
Export == PrintT("TSF_LAYOUT " \o ToString(<<sample, Before, Decision(After), Decision(Follow)>>))
=============================================================================
