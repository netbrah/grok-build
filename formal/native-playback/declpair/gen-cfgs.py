import os
os.makedirs("cfg", exist_ok=True); os.makedirs("logs", exist_ok=True); n = 0
invs = ["TypeOK","NoUnservableToolOnWire","NoUnrecordedCall","NoPostCallRefusal","NoSpuriousRefusal",
        "LoadedStrict","TestA","TestB","Protected","W_SendOnlyPlainCall"]
for shape in ["current","narrowed","disc"]:
  for inv in invs:
    with open(f"cfg/DP_L_{shape}__{inv}.cfg","w") as f:
      f.write(f'CONSTANTS\n  SHAPE = "{shape}"\nINIT Init\nNEXT Next\nINVARIANT {inv}\n'); n += 1
print(n)
